//! HTTP request body handling.
//!
//! This module provides body reading with support for:
//! - Content-Length based reading with size limits
//! - Chunked transfer encoding parsing
//! - Streaming API for large bodies
//! - Integration points for async I/O
//!
//! # Body Size Limits
//!
//! By default, bodies are limited to 1MB. This prevents denial-of-service
//! attacks via large payloads. The limit is configurable per-request.
//!
//! # Streaming
//!
//! Large bodies can be read incrementally via the body reader API,
//! which supports async I/O integration with checkpoints.
//!
//! # Example
//!
//! ```ignore
//! use fastapi_http::body::{BodyConfig, ContentLengthReader};
//!
//! let config = BodyConfig::default().with_max_size(1024 * 1024);
//! let mut reader = ContentLengthReader::new(body_bytes, 100, &config)?;
//!
//! let body = reader.read_all()?;
//! ```

use crate::parser::{BodyLength, ParseError, ParseLimits};

/// Default maximum body size (1MB).
pub const DEFAULT_MAX_BODY_SIZE: usize = 1024 * 1024;

/// Configuration for body reading.
#[derive(Debug, Clone)]
pub struct BodyConfig {
    /// Maximum body size in bytes.
    max_size: usize,
    /// Initial buffer capacity for streaming.
    initial_capacity: usize,
}

impl Default for BodyConfig {
    fn default() -> Self {
        Self {
            max_size: DEFAULT_MAX_BODY_SIZE,
            initial_capacity: 4096,
        }
    }
}

impl BodyConfig {
    /// Create a new body configuration with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the maximum body size.
    #[must_use]
    pub fn with_max_size(mut self, size: usize) -> Self {
        self.max_size = size;
        self
    }

    /// Set the initial buffer capacity.
    #[must_use]
    pub fn with_initial_capacity(mut self, capacity: usize) -> Self {
        self.initial_capacity = capacity;
        self
    }

    /// Returns the maximum body size.
    #[must_use]
    pub fn max_size(&self) -> usize {
        self.max_size
    }

    /// Returns the initial buffer capacity.
    #[must_use]
    pub fn initial_capacity(&self) -> usize {
        self.initial_capacity
    }
}

/// Error types for body reading.
#[derive(Debug)]
pub enum BodyError {
    /// Body exceeds maximum allowed size.
    TooLarge {
        /// The declared or actual size.
        size: usize,
        /// The maximum allowed size.
        max: usize,
    },
    /// Invalid chunked encoding.
    InvalidChunkedEncoding {
        /// Description of the error.
        detail: &'static str,
    },
    /// Incomplete body (need more data).
    Incomplete {
        /// Bytes received so far.
        received: usize,
        /// Expected total size (if known).
        expected: Option<usize>,
    },
    /// Unexpected end of input.
    UnexpectedEof,
    /// Parse error from underlying parser.
    Parse(ParseError),
}

impl std::fmt::Display for BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { size, max } => {
                write!(f, "body too large: {size} bytes exceeds limit of {max}")
            }
            Self::InvalidChunkedEncoding { detail } => {
                write!(f, "invalid chunked encoding: {detail}")
            }
            Self::Incomplete { received, expected } => {
                if let Some(exp) = expected {
                    write!(f, "incomplete body: received {received} of {exp} bytes")
                } else {
                    write!(f, "incomplete body: received {received} bytes")
                }
            }
            Self::UnexpectedEof => write!(f, "unexpected end of body"),
            Self::Parse(e) => write!(f, "parse error: {e}"),
        }
    }
}

impl std::error::Error for BodyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Parse(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ParseError> for BodyError {
    fn from(e: ParseError) -> Self {
        Self::Parse(e)
    }
}

// ============================================================================
// Content-Length Body Reading
// ============================================================================

/// Reads a body with a known Content-Length.
///
/// This reader validates that exactly `length` bytes are provided and
/// enforces the configured size limit.
#[derive(Debug)]
pub struct ContentLengthReader<'a> {
    buffer: &'a [u8],
    length: usize,
    position: usize,
    // Stored for potential future use (streaming chunk size configuration)
    #[allow(dead_code)]
    config: BodyConfig,
}

impl<'a> ContentLengthReader<'a> {
    /// Create a new Content-Length reader.
    ///
    /// # Arguments
    ///
    /// * `buffer` - The buffer containing body bytes
    /// * `length` - The Content-Length value
    /// * `config` - Body reading configuration
    ///
    /// # Errors
    ///
    /// Returns `BodyError::TooLarge` if `length` exceeds the configured maximum.
    pub fn new(buffer: &'a [u8], length: usize, config: &BodyConfig) -> Result<Self, BodyError> {
        // Check size limit before reading
        if length > config.max_size {
            return Err(BodyError::TooLarge {
                size: length,
                max: config.max_size,
            });
        }

        Ok(Self {
            buffer,
            length,
            position: 0,
            config: config.clone(),
        })
    }

    /// Returns the expected body length.
    #[must_use]
    pub fn length(&self) -> usize {
        self.length
    }

    /// Returns the number of bytes remaining.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.length.saturating_sub(self.position)
    }

    /// Returns true if all bytes have been read.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.position >= self.length
    }

    /// Read up to `max_bytes` into the provided buffer.
    ///
    /// Returns the number of bytes read.
    pub fn read(&mut self, dest: &mut [u8]) -> Result<usize, BodyError> {
        if self.is_complete() {
            return Ok(0);
        }

        let available = self.buffer.len().saturating_sub(self.position);
        let to_read = dest.len().min(self.remaining()).min(available);

        if to_read == 0 && !self.is_complete() {
            return Err(BodyError::Incomplete {
                received: self.position,
                expected: Some(self.length),
            });
        }

        dest[..to_read].copy_from_slice(&self.buffer[self.position..self.position + to_read]);
        self.position += to_read;

        Ok(to_read)
    }

    /// Read all remaining body bytes.
    ///
    /// # Errors
    ///
    /// Returns `BodyError::Incomplete` if the buffer doesn't contain enough data.
    pub fn read_all(&mut self) -> Result<Vec<u8>, BodyError> {
        if self.buffer.len() < self.length {
            return Err(BodyError::Incomplete {
                received: self.buffer.len(),
                expected: Some(self.length),
            });
        }

        let body = self.buffer[..self.length].to_vec();
        self.position = self.length;
        Ok(body)
    }

    /// Read all remaining body bytes as a borrowed slice.
    ///
    /// This is zero-copy when the entire body is already in the buffer.
    ///
    /// # Errors
    ///
    /// Returns `BodyError::Incomplete` if the buffer doesn't contain enough data.
    pub fn read_all_borrowed(&self) -> Result<&'a [u8], BodyError> {
        if self.buffer.len() < self.length {
            return Err(BodyError::Incomplete {
                received: self.buffer.len(),
                expected: Some(self.length),
            });
        }

        Ok(&self.buffer[..self.length])
    }
}

// ============================================================================
// Chunked Transfer Encoding
// ============================================================================

/// State machine shared by buffered and streaming chunked bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkedState {
    ChunkSize,
    ChunkData { remaining: usize },
    ChunkDataEnd,
    Trailers,
    Complete,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkedStep {
    /// Framing bytes that the caller can discard.
    Skip(usize),
    /// One validated field line, including CRLF in the byte count.
    Trailer { count: usize, colon: usize },
    /// Decoded body bytes at the beginning of the caller's input.
    Data(usize),
    /// Read at most this many bytes without crossing a message boundary.
    NeedMore(usize),
    Complete,
}

/// Framing owns progress, but never stores or copies application data. Both
/// body readers use this machine so grammar and limits remain identical.
#[derive(Debug, Clone)]
struct ChunkedDecoder {
    state: ChunkedState,
    bytes_decoded: usize,
    wire_consumed: usize,
    max_size: usize,
    max_wire_size: usize,
    max_line_len: usize,
    max_metadata_size: usize,
    max_trailer_count: usize,
    extension_bytes: usize,
    trailer_bytes: usize,
    trailer_count: usize,
    line_scanned: usize,
}

impl ChunkedDecoder {
    fn new(max_size: usize, max_wire_size: usize, limits: &ParseLimits) -> Self {
        Self {
            state: ChunkedState::ChunkSize,
            bytes_decoded: 0,
            wire_consumed: 0,
            max_size,
            max_wire_size,
            max_line_len: limits.max_header_line_len,
            max_metadata_size: limits.max_headers_size,
            max_trailer_count: limits.max_header_count,
            extension_bytes: 0,
            trailer_bytes: 0,
            trailer_count: 0,
            line_scanned: 0,
        }
    }

    fn is_complete(&self) -> bool {
        self.state == ChunkedState::Complete
    }

    fn invalid(detail: &'static str) -> BodyError {
        BodyError::InvalidChunkedEncoding { detail }
    }

    fn account_wire(&mut self, count: usize) -> Result<(), BodyError> {
        let size = self
            .wire_consumed
            .checked_add(count)
            .ok_or(BodyError::TooLarge {
                size: usize::MAX,
                max: self.max_wire_size,
            })?;
        if size > self.max_wire_size {
            return Err(BodyError::TooLarge {
                size,
                max: self.max_wire_size,
            });
        }
        self.wire_consumed = size;
        Ok(())
    }

    fn need_more(&self, buffered: usize, wanted: usize) -> Result<ChunkedStep, BodyError> {
        let received = self.wire_consumed.saturating_add(buffered);
        if received >= self.max_wire_size {
            return Err(BodyError::TooLarge {
                size: received.saturating_add(1),
                max: self.max_wire_size,
            });
        }
        Ok(ChunkedStep::NeedMore(
            wanted.min(self.max_wire_size - received),
        ))
    }

    /// Scan only bytes not examined by earlier polls. A pending CR is revisited
    /// when its following byte arrives. Bytes after the first CRLF are untouched.
    fn line_end(&mut self, input: &[u8]) -> Result<Option<usize>, BodyError> {
        for index in self.line_scanned..input.len() {
            let byte = input[index];
            if byte == b'\r' {
                if index > self.max_line_len {
                    return Err(BodyError::TooLarge {
                        size: index.saturating_add(1),
                        max: self.max_line_len,
                    });
                }
                if let Some(next) = input.get(index + 1) {
                    if *next != b'\n' {
                        return Err(Self::invalid("invalid CR in chunk metadata"));
                    }
                    self.line_scanned = 0;
                    return Ok(Some(index));
                }
                self.line_scanned = index;
                return Ok(None);
            }
            if byte == b'\n' {
                return Err(Self::invalid("bare LF in chunk metadata"));
            }
            if index >= self.max_line_len {
                return Err(BodyError::TooLarge {
                    size: index.saturating_add(1),
                    max: self.max_line_len,
                });
            }
            self.line_scanned = index + 1;
        }
        Ok(None)
    }

    fn step(&mut self, input: &[u8], output_limit: usize) -> Result<ChunkedStep, BodyError> {
        let result = self.step_inner(input, output_limit.max(1));
        if result.is_err() {
            self.state = ChunkedState::Error;
        }
        result
    }

    fn step_inner(&mut self, input: &[u8], output_limit: usize) -> Result<ChunkedStep, BodyError> {
        match self.state {
            ChunkedState::ChunkSize => {
                let Some(end) = self.line_end(input)? else {
                    return self.need_more(input.len(), 1);
                };
                let (size, extension_bytes) = parse_chunk_size_line(&input[..end])?;
                self.extension_bytes = self.extension_bytes.checked_add(extension_bytes).ok_or(
                    BodyError::TooLarge {
                        size: usize::MAX,
                        max: self.max_metadata_size,
                    },
                )?;
                if self.extension_bytes > self.max_metadata_size {
                    return Err(BodyError::TooLarge {
                        size: self.extension_bytes,
                        max: self.max_metadata_size,
                    });
                }
                let announced =
                    self.bytes_decoded
                        .checked_add(size)
                        .ok_or(BodyError::TooLarge {
                            size: usize::MAX,
                            max: self.max_size,
                        })?;
                if announced > self.max_size {
                    return Err(BodyError::TooLarge {
                        size: announced,
                        max: self.max_size,
                    });
                }
                self.account_wire(end + 2)?;
                self.state = if size == 0 {
                    ChunkedState::Trailers
                } else {
                    ChunkedState::ChunkData { remaining: size }
                };
                Ok(ChunkedStep::Skip(end + 2))
            }
            ChunkedState::ChunkData { remaining } => {
                let count = remaining.min(input.len()).min(output_limit);
                if count == 0 {
                    return self.need_more(0, remaining.min(output_limit));
                }
                self.account_wire(count)?;
                self.bytes_decoded += count; // The announced total was checked above.
                self.state = if count == remaining {
                    ChunkedState::ChunkDataEnd
                } else {
                    ChunkedState::ChunkData {
                        remaining: remaining - count,
                    }
                };
                Ok(ChunkedStep::Data(count))
            }
            ChunkedState::ChunkDataEnd => {
                if input.first().is_some_and(|byte| *byte != b'\r')
                    || input.get(1).is_some_and(|byte| *byte != b'\n')
                {
                    return Err(Self::invalid("expected CRLF after chunk data"));
                }
                if input.len() < 2 {
                    return self.need_more(input.len(), 2 - input.len());
                }
                self.account_wire(2)?;
                self.state = ChunkedState::ChunkSize;
                Ok(ChunkedStep::Skip(2))
            }
            ChunkedState::Trailers => {
                let Some(end) = self.line_end(input)? else {
                    let received = self.trailer_bytes.saturating_add(input.len());
                    if received >= self.max_metadata_size {
                        return Err(BodyError::TooLarge {
                            size: received.saturating_add(1),
                            max: self.max_metadata_size,
                        });
                    }
                    return self.need_more(input.len(), 1);
                };
                self.trailer_bytes =
                    self.trailer_bytes
                        .checked_add(end + 2)
                        .ok_or(BodyError::TooLarge {
                            size: usize::MAX,
                            max: self.max_metadata_size,
                        })?;
                if self.trailer_bytes > self.max_metadata_size {
                    return Err(BodyError::TooLarge {
                        size: self.trailer_bytes,
                        max: self.max_metadata_size,
                    });
                }
                if end == 0 {
                    self.account_wire(2)?;
                    self.state = ChunkedState::Complete;
                    return Ok(ChunkedStep::Skip(2));
                }
                let colon = validate_trailer_line(&input[..end])?;
                self.trailer_count =
                    self.trailer_count
                        .checked_add(1)
                        .ok_or(BodyError::TooLarge {
                            size: usize::MAX,
                            max: self.max_trailer_count,
                        })?;
                if self.trailer_count > self.max_trailer_count {
                    return Err(BodyError::TooLarge {
                        size: self.trailer_count,
                        max: self.max_trailer_count,
                    });
                }
                let count = end + 2;
                self.account_wire(count)?;
                Ok(ChunkedStep::Trailer { count, colon })
            }
            ChunkedState::Complete => Ok(ChunkedStep::Complete),
            ChunkedState::Error => Err(Self::invalid("chunk decoder has already failed")),
        }
    }

    /// Probe buffered framing without copying payload bytes or changing progress.
    fn buffered_status(&self, mut input: &[u8]) -> Result<bool, BodyError> {
        let mut probe = self.clone();
        loop {
            match probe.step(input, usize::MAX)? {
                ChunkedStep::Skip(count) | ChunkedStep::Data(count) | ChunkedStep::Trailer { count, .. } => {
                    input = &input[count..];
                }
                ChunkedStep::Complete => return Ok(true),
                ChunkedStep::NeedMore(_) => return Ok(false),
            }
        }
    }
}

fn is_chunk_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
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
                | b'^'
                | b'_'
                | b'\x60'
                | b'|'
                | b'~'
        )
}

fn skip_chunk_bws(line: &[u8], position: &mut usize) {
    while matches!(line.get(*position), Some(b' ' | b'\t')) {
        *position += 1;
    }
}

/// RFC 9112 section 7.1.1: validate ignored extension syntax, including quoted
/// strings and BWS. A size is strictly 1*HEXDIG; signs and surrounding whitespace
/// without a following extension are not valid chunk sizes.
fn parse_chunk_size_line(line: &[u8]) -> Result<(usize, usize), BodyError> {
    let mut size = 0usize;
    let mut position = 0;
    while let Some(byte) = line.get(position) {
        let digit = match *byte {
            b'0'..=b'9' => *byte - b'0',
            b'a'..=b'f' => *byte - b'a' + 10,
            b'A'..=b'F' => *byte - b'A' + 10,
            _ => break,
        };
        size = size
            .checked_mul(16)
            .and_then(|value| value.checked_add(usize::from(digit)))
            .ok_or_else(|| ChunkedDecoder::invalid("chunk size overflows usize"))?;
        position += 1;
    }
    if position == 0 {
        return Err(ChunkedDecoder::invalid("invalid hex chunk size"));
    }
    let size_digits = position;
    while position < line.len() {
        skip_chunk_bws(line, &mut position);
        if line.get(position) != Some(&b';') {
            return Err(ChunkedDecoder::invalid("invalid chunk extension separator"));
        }
        position += 1;
        skip_chunk_bws(line, &mut position);
        let name_start = position;
        while line
            .get(position)
            .is_some_and(|byte| is_chunk_token_byte(*byte))
        {
            position += 1;
        }
        if position == name_start {
            return Err(ChunkedDecoder::invalid("invalid chunk extension name"));
        }
        let name_end = position;
        skip_chunk_bws(line, &mut position);
        if line.get(position) != Some(&b'=') {
            // Whitespace here belongs to the next extension's BWS, if any.
            position = name_end;
            continue;
        }
        position += 1;
        skip_chunk_bws(line, &mut position);
        if line.get(position) == Some(&b'"') {
            position += 1;
            loop {
                let Some(byte) = line.get(position).copied() else {
                    return Err(ChunkedDecoder::invalid(
                        "unterminated chunk extension value",
                    ));
                };
                position += 1;
                if byte == b'"' {
                    break;
                }
                if byte == b'\\' {
                    let Some(escaped) = line.get(position).copied() else {
                        return Err(ChunkedDecoder::invalid("incomplete chunk extension escape"));
                    };
                    if escaped != b'\t' && !(b' '..=b'~').contains(&escaped) && escaped < 0x80 {
                        return Err(ChunkedDecoder::invalid("invalid chunk extension escape"));
                    }
                    position += 1;
                } else if byte != b'\t'
                    && byte != b' '
                    && byte != b'!'
                    && !(b'#'..=b'[').contains(&byte)
                    && !(b']'..=b'~').contains(&byte)
                    && byte < 0x80
                {
                    return Err(ChunkedDecoder::invalid("invalid chunk extension value"));
                }
            }
        } else {
            let value_start = position;
            while line
                .get(position)
                .is_some_and(|byte| is_chunk_token_byte(*byte))
            {
                position += 1;
            }
            if position == value_start {
                return Err(ChunkedDecoder::invalid("invalid chunk extension value"));
            }
        }
    }
    Ok((size, line.len() - size_digits))
}

/// Return the name/value separator after validating the complete field line.
/// Reject malformed fields and fields whose late arrival could change framing,
/// routing, authentication, or interpretation of the already delivered body.
fn validate_trailer_line(line: &[u8]) -> Result<usize, BodyError> {
    let Some(colon) = line.iter().position(|byte| *byte == b':') else {
        return Err(ChunkedDecoder::invalid("chunk trailer has no colon"));
    };
    let name = &line[..colon];
    if name.is_empty() || !name.iter().all(|byte| is_chunk_token_byte(*byte)) {
        return Err(ChunkedDecoder::invalid("invalid chunk trailer name"));
    }
    if line[colon + 1..]
        .iter()
        .any(|byte| (*byte < b' ' && *byte != b'\t') || *byte == 0x7f)
    {
        return Err(ChunkedDecoder::invalid("invalid chunk trailer value"));
    }
    const FORBIDDEN: &[&[u8]] = &[
        b"content-length",
        b"transfer-encoding",
        b"host",
        b"connection",
        b"trailer",
        b"upgrade",
        b"expect",
        b"authorization",
        b"proxy-authorization",
        b"cookie",
        b"content-encoding",
        b"content-type",
        b"content-range",
    ];
    if FORBIDDEN
        .iter()
        .any(|field| name.eq_ignore_ascii_case(field))
    {
        return Err(ChunkedDecoder::invalid("forbidden chunk trailer field"));
    }
    Ok(colon)
}

fn append_trailer(headers: &mut Headers, line: &[u8], colon: usize) {
    // The decoder already established that every name byte is an ASCII token.
    let name = std::str::from_utf8(&line[..colon]).expect("validated trailer name");
    headers.append_from_slice(name, line[colon + 1..].trim_ascii());
}

/// Parses chunked transfer encoding using the same framing machine as the
/// streaming reader. The exact consumed byte count excludes pipelined requests.
#[derive(Debug)]
pub struct ChunkedReader<'a> {
    buffer: &'a [u8],
    position: usize,
    decoder: ChunkedDecoder,
    trailers: Headers,
    initial_capacity: usize,
}

impl<'a> ChunkedReader<'a> {
    /// Create a new chunked reader with default metadata limits.
    #[must_use]
    pub fn new(buffer: &'a [u8], config: &BodyConfig) -> Self {
        Self::with_limits(buffer, config, usize::MAX, &ParseLimits::default())
    }

    pub(crate) fn with_limits(
        buffer: &'a [u8],
        config: &BodyConfig,
        max_wire_size: usize,
        limits: &ParseLimits,
    ) -> Self {
        Self {
            buffer,
            position: 0,
            decoder: ChunkedDecoder::new(config.max_size, max_wire_size, limits),
            trailers: Headers::default(),
            initial_capacity: config.initial_capacity.min(config.max_size),
        }
    }

    /// Returns true if parsing is complete.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.decoder.is_complete()
    }

    /// Returns the total decoded body size so far.
    #[must_use]
    pub fn total_size(&self) -> usize {
        self.decoder.bytes_decoded
    }

    /// Decode all chunks into a single buffer.
    ///
    /// # Errors
    ///
    /// Returns an error for incomplete or malformed framing, or a body exceeding
    /// the configured decoded, wire, or metadata limits.
    pub fn decode_all(&mut self) -> Result<Vec<u8>, BodyError> {
        let mut output = Vec::with_capacity(self.initial_capacity);
        loop {
            match self
                .decoder
                .step(&self.buffer[self.position..], usize::MAX)?
            {
                ChunkedStep::Skip(count) => self.position += count,
                ChunkedStep::Trailer { count, colon } => {
                    let line = &self.buffer[self.position..self.position + count - 2];
                    append_trailer(&mut self.trailers, line, colon);
                    self.position += count;
                }
                ChunkedStep::Data(count) => {
                    output.extend_from_slice(&self.buffer[self.position..self.position + count]);
                    self.position += count;
                }
                ChunkedStep::Complete => return Ok(output),
                ChunkedStep::NeedMore(_) => {
                    return Err(BodyError::Incomplete {
                        received: self.position,
                        expected: None,
                    });
                }
            }
        }
    }

    /// Returns the number of bytes consumed from the raw buffer.
    #[must_use]
    pub fn bytes_consumed(&self) -> usize {
        self.position
    }
}

// ============================================================================
// Body Parsing from Headers
// ============================================================================

/// Parse a request body from a buffer given the body length indicator.
///
/// This is the main entry point for body parsing. It dispatches to the
/// appropriate reader based on Content-Length or Transfer-Encoding.
///
/// # Arguments
///
/// * `buffer` - The buffer containing the body (after headers)
/// * `body_length` - The body length indicator from header parsing
/// * `config` - Body reading configuration
///
/// # Returns
///
/// Returns the parsed body bytes, or `None` if no body is expected.
///
/// # Errors
///
/// Returns an error if:
/// - The body exceeds the configured size limit
/// - The chunked encoding is malformed
/// - The buffer is incomplete
pub fn parse_body(
    buffer: &[u8],
    body_length: BodyLength,
    config: &BodyConfig,
) -> Result<Option<Vec<u8>>, BodyError> {
    let (body, _) = parse_body_with_consumed(buffer, body_length, config)?;
    Ok(body)
}

/// Parse a request body and return both the decoded body and bytes consumed.
///
/// This is useful for incremental parsing to determine request boundaries.
///
/// # Errors
///
/// Returns an error if:
/// - The body exceeds the configured size limit
/// - The chunked encoding is malformed
/// - The buffer is incomplete
pub fn parse_body_with_consumed(
    buffer: &[u8],
    body_length: BodyLength,
    config: &BodyConfig,
) -> Result<(Option<Vec<u8>>, usize), BodyError> {
    parse_body_with_consumed_and_limits(
        buffer,
        body_length,
        config,
        usize::MAX,
        &ParseLimits::default(),
    )
    .map(|(body, consumed, _)| (body, consumed))
}

/// Parse with the connection's remaining wire budget and metadata limits.
/// Buffered and streamed requests must enforce identical framing restrictions.
pub(crate) fn parse_body_with_consumed_and_limits(
    buffer: &[u8],
    body_length: BodyLength,
    config: &BodyConfig,
    max_wire_size: usize,
    limits: &ParseLimits,
) -> Result<(Option<Vec<u8>>, usize, Option<Headers>), BodyError> {
    match body_length {
        BodyLength::None => Ok((None, 0, None)),
        BodyLength::ContentLength(len) => {
            if len > max_wire_size {
                return Err(BodyError::TooLarge {
                    size: len,
                    max: max_wire_size,
                });
            }
            if len == 0 {
                return Ok((Some(Vec::new()), 0, None));
            }
            let mut reader = ContentLengthReader::new(buffer, len, config)?;
            let body = reader.read_all()?;
            Ok((Some(body), len, None))
        }
        BodyLength::Chunked => {
            let mut reader = ChunkedReader::with_limits(buffer, config, max_wire_size, limits);
            let body = reader.decode_all()?;
            let consumed = reader.bytes_consumed();
            let trailers = (!reader.trailers.is_empty()).then_some(reader.trailers);
            Ok((Some(body), consumed, trailers))
        }
        BodyLength::Conflicting => Err(BodyError::InvalidChunkedEncoding {
            detail: "conflicting body length indicators",
        }),
    }
}

/// Validates body size against Content-Length header before reading.
///
/// Call this early (before buffering) to reject oversized requests.
///
/// # Arguments
///
/// * `content_length` - The Content-Length header value
/// * `config` - Body reading configuration
///
/// # Errors
///
/// Returns `BodyError::TooLarge` if the content length exceeds the limit.
pub fn validate_content_length(
    content_length: usize,
    config: &BodyConfig,
) -> Result<(), BodyError> {
    if content_length > config.max_size {
        return Err(BodyError::TooLarge {
            size: content_length,
            max: config.max_size,
        });
    }
    Ok(())
}

// ============================================================================
// Async Streaming Body Readers
// ============================================================================

use asupersync::io::AsyncRead;
use asupersync::stream::Stream;
use fastapi_core::{Headers, RequestBodyStreamError};
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};

/// Default threshold for enabling streaming (64KB).
///
/// Bodies larger than this will be streamed rather than buffered entirely.
pub const DEFAULT_STREAMING_THRESHOLD: usize = 64 * 1024;

/// Connection-owned delivery queue for a multiplexed request. Only the
/// connection reads frames; the application returns receive credit by taking
/// chunks. The HTTP/2 receive window bounds the queued payload independently
/// of the application's total body-size limit.
pub(crate) struct H2IncomingBodyOwner {
    state: Arc<Mutex<H2IncomingBodyState>>,
}

struct H2IncomingBodyState {
    chunks: VecDeque<Vec<u8>>,
    queued: usize,
    released: usize,
    ended: bool,
    consumer_open: bool,
    error: Option<RequestBodyStreamError>,
    consumer: Option<Waker>,
    owner: Option<Waker>,
}

struct H2IncomingBodyStream {
    state: Arc<Mutex<H2IncomingBodyState>>,
    terminal: bool,
}

impl H2IncomingBodyOwner {
    pub(crate) fn new(content_length: Option<usize>) -> (Self, fastapi_core::Body) {
        let state = Arc::new(Mutex::new(H2IncomingBodyState {
            chunks: VecDeque::new(),
            queued: 0,
            released: 0,
            ended: false,
            consumer_open: true,
            error: None,
            consumer: None,
            owner: None,
        }));
        let stream = H2IncomingBodyStream {
            state: Arc::clone(&state),
            terminal: false,
        };
        let body = match content_length {
            Some(length) => fastapi_core::Body::streaming_with_size(stream, length),
            None => fastapi_core::Body::streaming(stream),
        };
        (Self { state }, body)
    }

    /// Enqueue already-validated payload. Empty DATA carries no application
    /// chunk, and tiny frames share a bounded allocation instead of allocating
    /// one queue entry per byte. Padding is accounted by the transport.
    pub(crate) fn push(&self, data: &[u8]) {
        const CHUNK_SIZE: usize = 16 * 1024;
        let consumer = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.ended || data.is_empty() {
                return;
            }
            if !state.consumer_open {
                state.released += data.len();
                return;
            }
            state.queued += data.len();
            let mut remaining = data;
            if let Some(tail) = state.chunks.back_mut() {
                let take = remaining.len().min(CHUNK_SIZE - tail.len());
                tail.extend_from_slice(&remaining[..take]);
                remaining = &remaining[take..];
            }
            for chunk in remaining.chunks(CHUNK_SIZE) {
                state.chunks.push_back(chunk.to_vec());
            }
            state.consumer.take()
        };
        if let Some(waker) = consumer {
            waker.wake();
        }
    }

    pub(crate) fn complete(&self) {
        let consumer = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.ended = true;
            state.consumer.take()
        };
        if let Some(waker) = consumer {
            waker.wake();
        }
    }

    /// Returns newly consumed/discarded payload and registers the connection's
    /// wakeup even when the handler has moved its body to another future.
    pub(crate) fn take_released(&self, task: &Context<'_>) -> usize {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .owner
            .as_ref()
            .is_none_or(|waker| !waker.will_wake(task.waker()))
        {
            state.owner = Some(task.waker().clone());
        }
        std::mem::take(&mut state.released)
    }

    /// Revoke escaped readers before dependency cleanup. Undelivered bytes
    /// must never appear as a successful EOF after reset, timeout or shutdown.
    pub(crate) fn fail(&self, error: RequestBodyStreamError) {
        let (consumer, owner) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.error.get_or_insert(error);
            state.ended = true;
            state.chunks.clear();
            let queued = std::mem::take(&mut state.queued);
            state.released += queued;
            (state.consumer.take(), state.owner.take())
        };
        if let Some(waker) = consumer {
            waker.wake();
        }
        if let Some(waker) = owner {
            waker.wake();
        }
    }
}

impl Drop for H2IncomingBodyOwner {
    fn drop(&mut self) {
        let incomplete = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            !state.ended || state.queued != 0
        };
        if incomplete {
            self.fail(RequestBodyStreamError::ConnectionClosed);
        } else {
            let (consumer, owner) = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (state.consumer.take(), state.owner.take())
            };
            drop(owner);
            if let Some(waker) = consumer {
                waker.wake();
            }
        }
    }
}

impl Stream for H2IncomingBodyStream {
    type Item = Result<Vec<u8>, RequestBodyStreamError>;

    fn poll_next(mut self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.terminal {
            return Poll::Ready(None);
        }
        let (result, owner) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(error) = state.error.clone() {
                (Poll::Ready(Some(Err(error))), None)
            } else if let Some(chunk) = state.chunks.pop_front() {
                state.queued -= chunk.len();
                state.released += chunk.len();
                (Poll::Ready(Some(Ok(chunk))), state.owner.take())
            } else if state.ended {
                (Poll::Ready(None), None)
            } else {
                if state
                    .consumer
                    .as_ref()
                    .is_none_or(|waker| !waker.will_wake(task.waker()))
                {
                    state.consumer = Some(task.waker().clone());
                }
                (Poll::Pending, None)
            }
        };
        if matches!(result, Poll::Ready(None | Some(Err(_)))) {
            self.terminal = true;
        }
        if let Some(waker) = owner {
            waker.wake();
        }
        result
    }
}

impl Drop for H2IncomingBodyStream {
    fn drop(&mut self) {
        let (owner, consumer) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.consumer_open = false;
            state.chunks.clear();
            let queued = std::mem::take(&mut state.queued);
            state.released += queued;
            (state.owner.take(), state.consumer.take())
        };
        drop(consumer);
        if let Some(waker) = owner {
            waker.wake();
        }
    }
}

/// Configuration for async body streaming.
#[derive(Debug, Clone)]
pub struct StreamingBodyConfig {
    /// Threshold above which bodies are streamed.
    pub streaming_threshold: usize,
    /// Size of each read chunk.
    pub chunk_size: usize,
    /// Maximum body size (enforced during streaming).
    pub max_size: usize,
}

impl Default for StreamingBodyConfig {
    fn default() -> Self {
        Self {
            streaming_threshold: DEFAULT_STREAMING_THRESHOLD,
            chunk_size: 8 * 1024, // 8KB chunks
            max_size: DEFAULT_MAX_BODY_SIZE,
        }
    }
}

impl StreamingBodyConfig {
    /// Create a new streaming config with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the streaming threshold.
    #[must_use]
    pub fn with_streaming_threshold(mut self, threshold: usize) -> Self {
        self.streaming_threshold = threshold;
        self
    }

    /// Set the chunk size for reads.
    ///
    /// Note: For network efficiency, values below 1KB are allowed but not recommended
    /// for production use.
    #[must_use]
    pub fn with_chunk_size(mut self, size: usize) -> Self {
        self.chunk_size = size.max(1); // Minimum 1 byte (for testing)
        self
    }

    /// Set the maximum body size.
    #[must_use]
    pub fn with_max_size(mut self, size: usize) -> Self {
        self.max_size = size;
        self
    }

    /// Returns true if the given content length should be streamed.
    #[must_use]
    pub fn should_stream(&self, content_length: usize) -> bool {
        content_length > self.streaming_threshold
    }
}

/// An async stream that reads a Content-Length body in chunks.
///
/// This stream first yields any buffered data from the parser, then
/// continues reading from the underlying async reader until the
/// expected length is reached.
///
/// # Memory Efficiency
///
/// Only one chunk is buffered at a time, making this suitable for
/// streaming large request bodies without excessive memory usage.
pub struct AsyncContentLengthStream<R> {
    /// Optional reader for more data (None after initial buffer exhausted and no reader).
    reader: Option<R>,
    /// Initial buffer from parser.
    initial_buffer: Vec<u8>,
    /// Position in initial buffer.
    initial_position: usize,
    /// Expected total size from Content-Length.
    expected_size: usize,
    /// Bytes read so far.
    bytes_read: usize,
    /// Chunk size for reads.
    chunk_size: usize,
    /// Maximum allowed size.
    max_size: usize,
    /// Read buffer (reused across reads).
    read_buffer: Vec<u8>,
    /// Whether the stream is complete.
    complete: bool,
    /// Whether an error occurred.
    error: bool,
}

impl<R> AsyncContentLengthStream<R>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
{
    /// Create a new Content-Length stream.
    ///
    /// # Arguments
    ///
    /// * `initial_buffer` - Any bytes already buffered by the parser
    /// * `reader` - The async reader for remaining bytes
    /// * `content_length` - Expected total body size
    /// * `config` - Streaming configuration
    pub fn new(
        initial_buffer: Vec<u8>,
        reader: R,
        content_length: usize,
        config: &StreamingBodyConfig,
    ) -> Self {
        let chunk_size = config.chunk_size.max(1);
        Self {
            reader: Some(reader),
            initial_buffer,
            initial_position: 0,
            expected_size: content_length,
            bytes_read: 0,
            chunk_size,
            max_size: config.max_size,
            read_buffer: vec![0u8; chunk_size],
            complete: false,
            error: false,
        }
    }

    /// Create a Content-Length stream with default config.
    pub fn with_defaults(initial_buffer: Vec<u8>, reader: R, content_length: usize) -> Self {
        Self::new(
            initial_buffer,
            reader,
            content_length,
            &StreamingBodyConfig::default(),
        )
    }

    /// Returns the expected total size.
    #[must_use]
    pub fn expected_size(&self) -> usize {
        self.expected_size
    }

    /// Returns the number of bytes read so far.
    #[must_use]
    pub fn bytes_read(&self) -> usize {
        self.bytes_read
    }

    /// Returns the remaining bytes to read.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.expected_size.saturating_sub(self.bytes_read)
    }

    /// Returns true if the stream is complete.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.error && self.bytes_read == self.expected_size
    }

    /// Recover the reader and bytes after this request's declared body.
    /// Socket reads never extend past that boundary; only the parser's initial
    /// buffer can contain bytes for a following pipelined request.
    fn into_parts(mut self) -> (R, Vec<u8>) {
        let reader = self
            .reader
            .take()
            .expect("content-length reader is retained between polls");
        self.initial_buffer.drain(..self.initial_position);
        (reader, self.initial_buffer)
    }

    fn initial_remaining(&self) -> usize {
        self.initial_buffer
            .len()
            .saturating_sub(self.initial_position)
    }
}

impl<R> Stream for AsyncContentLengthStream<R>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
{
    type Item = Result<Vec<u8>, RequestBodyStreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // Check if complete or error
        if self.complete || self.error {
            return Poll::Ready(None);
        }

        // Check size limit
        if self.bytes_read > self.max_size {
            self.error = true;
            let bytes_read = self.bytes_read;
            let max_size = self.max_size;
            return Poll::Ready(Some(Err(RequestBodyStreamError::TooLarge {
                received: bytes_read,
                max: max_size,
            })));
        }

        // Check if we've read all expected bytes
        if self.bytes_read >= self.expected_size {
            self.complete = true;
            return Poll::Ready(None);
        }

        let remaining_for_body = self.expected_size.saturating_sub(self.bytes_read);
        let remaining_budget = self.max_size.saturating_sub(self.bytes_read);
        if remaining_for_body > 0 && remaining_budget == 0 {
            self.error = true;
            return Poll::Ready(Some(Err(RequestBodyStreamError::TooLarge {
                received: self.bytes_read.saturating_add(1),
                max: self.max_size,
            })));
        }

        // First, try to yield from initial buffer
        let initial_remaining = self.initial_remaining();
        if initial_remaining > 0 {
            let chunk_size = self
                .chunk_size
                .min(initial_remaining)
                .min(remaining_for_body)
                .min(remaining_budget);

            if chunk_size > 0 {
                let start = self.initial_position;
                let chunk = self.initial_buffer[start..start + chunk_size].to_vec();
                self.initial_position += chunk_size;
                self.bytes_read += chunk_size;
                return Poll::Ready(Some(Ok(chunk)));
            }
        }

        // Initial buffer exhausted, read from reader
        let remaining = self.expected_size.saturating_sub(self.bytes_read);
        let to_read = self.chunk_size.min(remaining).min(remaining_budget);

        if to_read == 0 {
            self.complete = true;
            return Poll::Ready(None);
        }

        // Ensure buffer is sized appropriately
        if self.read_buffer.len() < to_read {
            self.read_buffer.resize(to_read, 0);
        }

        // Take reader temporarily to avoid borrow conflicts
        let mut reader = match self.reader.take() {
            Some(r) => r,
            None => {
                self.error = true;
                return Poll::Ready(Some(Err(RequestBodyStreamError::ConnectionClosed)));
            }
        };

        // Perform the read and extract result before modifying self
        let read_result = {
            let mut read_buf = asupersync::io::ReadBuf::new(&mut self.read_buffer[..to_read]);
            match Pin::new(&mut reader).poll_read(cx, &mut read_buf) {
                Poll::Ready(Ok(())) => {
                    let n = read_buf.filled().len();
                    let chunk = read_buf.filled().to_vec();
                    Poll::Ready(Ok((n, chunk)))
                }
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
                Poll::Pending => Poll::Pending,
            }
        };

        // The connection owner must retain the read half after EOF and I/O
        // failure too, so it can revoke all body handles before finalization.
        self.reader = Some(reader);
        match read_result {
            Poll::Ready(Ok((n, chunk))) => {
                if n == 0 {
                    // EOF before expected bytes - incomplete body
                    self.error = true;
                    return Poll::Ready(Some(Err(RequestBodyStreamError::ConnectionClosed)));
                }

                self.bytes_read += n;

                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Err(e)) => {
                self.error = true;
                Poll::Ready(Some(Err(RequestBodyStreamError::Io(e.to_string()))))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// The connection's ownership of a streamed request body. The application gets
/// a separate stream handle, so moving that handle into a response or external
/// state cannot take ownership of the live connection away from its server.
pub(crate) struct IncomingBodyOwner<R> {
    state: Arc<Mutex<IncomingBodyState<R>>>,
}

enum IncomingBodyDecoder<R> {
    ContentLength(AsyncContentLengthStream<R>),
    Chunked(AsyncChunkedStream<R>),
}

impl<R> IncomingBodyDecoder<R>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
{
    fn is_complete(&self) -> bool {
        match self {
            Self::ContentLength(decoder) => decoder.is_complete(),
            Self::Chunked(decoder) => decoder.is_complete(),
        }
    }

    fn is_fully_buffered(&self) -> bool {
        match self {
            Self::ContentLength(decoder) => {
                !decoder.error
                    && decoder.expected_size <= decoder.max_size
                    && decoder.initial_remaining() >= decoder.remaining()
            }
            Self::Chunked(decoder) => decoder.is_fully_buffered(),
        }
    }

    fn pending_error(&self) -> Option<RequestBodyStreamError> {
        match self {
            Self::ContentLength(_) => None,
            Self::Chunked(decoder) => decoder.pending_error.clone(),
        }
    }

    fn into_parts(self) -> (R, Vec<u8>) {
        match self {
            Self::ContentLength(decoder) => decoder.into_parts(),
            Self::Chunked(decoder) => decoder.into_parts(),
        }
    }

    fn poll_next(
        &mut self,
        task: &mut Context<'_>,
    ) -> Poll<Option<Result<Vec<u8>, RequestBodyStreamError>>> {
        match self {
            Self::ContentLength(decoder) => Pin::new(decoder).poll_next(task),
            // The owner wakes cooperative polls only after releasing its mutex.
            Self::Chunked(decoder) => decoder.poll_next_inner(task),
        }
    }

    fn take_needs_wake(&mut self) -> bool {
        match self {
            Self::ContentLength(_) => false,
            Self::Chunked(decoder) => std::mem::take(&mut decoder.needs_wake),
        }
    }
}

struct IncomingBodyState<R> {
    decoder: Option<IncomingBodyDecoder<R>>,
    error: Option<RequestBodyStreamError>,
    finished: Option<Waker>,
    consumer: Option<Waker>,
}

struct IncomingBodyStream<R> {
    state: Arc<Mutex<IncomingBodyState<R>>>,
    terminal: bool,
}

/// Recovered ownership after the application body handle has been revoked.
/// Only complete, error-free framing permits keepalive and reuse of `unread`.
pub(crate) struct IncomingBodyParts<R> {
    pub(crate) reader: R,
    pub(crate) unread: Vec<u8>,
    pub(crate) complete: bool,
    pub(crate) error: Option<RequestBodyStreamError>,
}

impl<R> IncomingBodyOwner<R>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
{
    pub(crate) fn content_length(
        initial_buffer: Vec<u8>,
        reader: R,
        length: usize,
        config: &StreamingBodyConfig,
    ) -> (Self, fastapi_core::Body) {
        Self::from_decoder(
            IncomingBodyDecoder::ContentLength(AsyncContentLengthStream::new(
                initial_buffer,
                reader,
                length,
                config,
            )),
            Some(length),
        )
    }

    #[cfg(test)]
    pub(crate) fn chunked(
        initial_buffer: Vec<u8>,
        reader: R,
        config: &StreamingBodyConfig,
        max_wire_size: usize,
        limits: &ParseLimits,
    ) -> (Self, fastapi_core::Body) {
        Self::chunked_with_trailers(initial_buffer, reader, config, max_wire_size, limits, None)
    }

    pub(crate) fn chunked_with_trailers(
        initial_buffer: Vec<u8>,
        reader: R,
        config: &StreamingBodyConfig,
        max_wire_size: usize,
        limits: &ParseLimits,
        trailer_target: Option<Arc<OnceLock<Headers>>>,
    ) -> (Self, fastapi_core::Body) {
        let mut stream = AsyncChunkedStream::with_limits(
            initial_buffer, reader, config, max_wire_size, limits,
        );
        stream.trailer_target = trailer_target;
        Self::from_decoder(IncomingBodyDecoder::Chunked(stream), None)
    }

    fn from_decoder(
        decoder: IncomingBodyDecoder<R>,
        length: Option<usize>,
    ) -> (Self, fastapi_core::Body) {
        let error = decoder.pending_error();
        let state = Arc::new(Mutex::new(IncomingBodyState {
            decoder: Some(decoder),
            error,
            finished: None,
            consumer: None,
        }));
        let stream = IncomingBodyStream {
            state: Arc::clone(&state),
            terminal: false,
        };
        let body = match length {
            Some(length) => fastapi_core::Body::streaming_with_size(stream, length),
            None => fastapi_core::Body::streaming(stream),
        };
        (Self { state }, body)
    }

    pub(crate) fn is_complete(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.error.is_none()
            && state
                .decoder
                .as_ref()
                .is_some_and(IncomingBodyDecoder::is_complete)
    }

    /// Arrival is independent of application consumption. This only succeeds
    /// after complete, valid framing fits both the decoded and wire budgets.
    pub(crate) fn is_fully_buffered(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.error.is_none()
            && state
                .decoder
                .as_ref()
                .is_some_and(IncomingBodyDecoder::is_fully_buffered)
    }

    pub(crate) fn error(&self) -> Option<RequestBodyStreamError> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .error
            .clone()
    }

    /// Notify the connection when body consumption has reached its framing
    /// boundary, or the decoder has failed. Prebuffered arrival can separately
    /// stop a read deadline through `is_fully_buffered`.
    pub(crate) fn poll_finished(&self, task: &mut Context<'_>) -> Poll<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.error.is_some()
            || state
                .decoder
                .as_ref()
                .is_none_or(IncomingBodyDecoder::is_complete)
        {
            return Poll::Ready(());
        }
        if state
            .finished
            .as_ref()
            .is_none_or(|waker| !waker.will_wake(task.waker()))
        {
            state.finished = Some(task.waker().clone());
        }
        Poll::Pending
    }

    /// Revoke every escaped application handle and recover transport ownership.
    /// Call before request cleanup, whether response delivery succeeded or not.
    pub(crate) fn finish(&mut self) -> Option<IncomingBodyParts<R>> {
        let (decoder, error, finished, consumer) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                state.decoder.take()?,
                state.error.clone(),
                state.finished.take(),
                state.consumer.take(),
            )
        };
        let complete = error.is_none() && decoder.is_complete();
        let (reader, unread) = decoder.into_parts();
        if let Some(waker) = finished {
            waker.wake();
        }
        if let Some(waker) = consumer {
            waker.wake();
        }
        Some(IncomingBodyParts {
            reader,
            unread,
            complete,
            error,
        })
    }
}

impl<R> Drop for IncomingBodyOwner<R> {
    fn drop(&mut self) {
        let (decoder, finished, consumer) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                state.decoder.take(),
                state.finished.take(),
                state.consumer.take(),
            )
        };
        // Do not retain the socket through an escaped application stream, or
        // invoke a reader destructor or waker while holding the shared mutex.
        drop(decoder);
        if let Some(waker) = finished {
            waker.wake();
        }
        if let Some(waker) = consumer {
            waker.wake();
        }
    }
}

impl<R> Stream for IncomingBodyStream<R>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
{
    type Item = Result<Vec<u8>, RequestBodyStreamError>;

    fn poll_next(mut self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.terminal {
            return Poll::Ready(None);
        }
        let (result, finished, needs_wake) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let result = match state.decoder.as_mut() {
                Some(decoder) => decoder.poll_next(task),
                None => Poll::Ready(Some(Err(RequestBodyStreamError::ConnectionClosed))),
            };
            let needs_wake = state
                .decoder
                .as_mut()
                .is_some_and(IncomingBodyDecoder::take_needs_wake);
            if result.is_pending() {
                if state
                    .consumer
                    .as_ref()
                    .is_none_or(|waker| !waker.will_wake(task.waker()))
                {
                    state.consumer = Some(task.waker().clone());
                }
            } else {
                state.consumer = None;
            }
            if let Poll::Ready(Some(Err(error))) = &result {
                state.error = Some(error.clone());
            }
            let finished = if state.error.is_some()
                || state
                    .decoder
                    .as_ref()
                    .is_none_or(IncomingBodyDecoder::is_complete)
            {
                state.finished.take()
            } else {
                None
            };
            (result, finished, needs_wake)
        };
        if matches!(result, Poll::Ready(None | Some(Err(_)))) {
            self.terminal = true;
        }
        if let Some(waker) = finished {
            waker.wake();
        }
        if needs_wake {
            task.waker().wake_by_ref();
        }
        result
    }
}

/// An async stream that decodes a chunked request body progressively.
///
/// Framing and trailers are validated before reuse of the connection. Socket
/// reads stop at the current framing/data boundary, and buffered pipeline bytes
/// are retained separately from the decoded and aggregate encoded-body limits.
pub struct AsyncChunkedStream<R> {
    reader: Option<R>,
    trailers: Headers,
    trailer_target: Option<Arc<OnceLock<Headers>>>,
    decoder: ChunkedDecoder,
    chunk_size: usize,
    read_buffer: Vec<u8>,
    buffer: Vec<u8>,
    position: usize,
    /// Initial input can already contain the whole body, even when the handler
    /// has not consumed it. Cache the allocation-free framing probe once.
    fully_buffered: bool,
    /// Owner-backed streams defer cooperative wakeups until after unlocking.
    needs_wake: bool,
    /// An invalid buffered frame is observable before handler output begins.
    pending_error: Option<RequestBodyStreamError>,
}

impl<R> AsyncChunkedStream<R>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
{
    /// Create a stream with a decoded-body limit and default metadata limits.
    ///
    /// Initial bytes may include encoded framing and later pipelined requests;
    /// they are never compared directly with the decoded-body size limit.
    /// Framing and decoded-size errors are reported when the stream is polled.
    pub fn new(initial_buffer: Vec<u8>, reader: R, config: &StreamingBodyConfig) -> Self {
        Self::with_limits(
            initial_buffer,
            reader,
            config,
            usize::MAX,
            &ParseLimits::default(),
        )
    }

    /// Construct a stream, rejecting violations already visible in buffered input.
    ///
    /// # Errors
    ///
    /// Returns an error for known malformed framing or exceeded limits. Valid
    /// incomplete input is accepted; subsequent errors are delivered by polling.
    /// Encoded framing and pipelined bytes do not count toward the decoded cap.
    pub fn try_new(
        initial_buffer: Vec<u8>,
        reader: R,
        config: &StreamingBodyConfig,
    ) -> Result<Self, RequestBodyStreamError> {
        let mut stream = Self::new(initial_buffer, reader, config);
        if let Some(error) = stream.pending_error.take() {
            Err(error)
        } else {
            Ok(stream)
        }
    }

    fn with_limits(
        initial_buffer: Vec<u8>,
        reader: R,
        config: &StreamingBodyConfig,
        max_wire_size: usize,
        limits: &ParseLimits,
    ) -> Self {
        let mut decoder = ChunkedDecoder::new(config.max_size, max_wire_size, limits);
        let (fully_buffered, pending_error) = match decoder.buffered_status(&initial_buffer) {
            Ok(complete) => (complete, None),
            Err(error) => {
                decoder.state = ChunkedState::Error;
                (false, Some(Self::body_error(error)))
            }
        };
        let chunk_size = config.chunk_size.max(1).min(config.max_size.max(1));
        Self {
            reader: Some(reader),
            trailers: Headers::default(),
            trailer_target: None,
            decoder,
            chunk_size,
            read_buffer: vec![0u8; chunk_size],
            buffer: initial_buffer,
            position: 0,
            fully_buffered,
            needs_wake: false,
            pending_error,
        }
    }

    /// Create a chunked stream with default configuration.
    pub fn with_defaults(initial_buffer: Vec<u8>, reader: R) -> Self {
        Self::new(initial_buffer, reader, &StreamingBodyConfig::default())
    }

    /// Returns the number of decoded bytes delivered so far.
    #[must_use]
    pub fn bytes_decoded(&self) -> usize {
        self.decoder.bytes_decoded
    }

    /// Returns true after the final chunk and complete trailer terminator.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.decoder.is_complete()
    }

    fn body_error(error: BodyError) -> RequestBodyStreamError {
        match error {
            BodyError::TooLarge { size, max } => RequestBodyStreamError::TooLarge {
                received: size,
                max,
            },
            error => RequestBodyStreamError::InvalidFraming(error.to_string()),
        }
    }

    fn is_fully_buffered(&self) -> bool {
        self.decoder.state != ChunkedState::Error
            && (self.fully_buffered || self.decoder.is_complete())
    }

    fn into_parts(mut self) -> (R, Vec<u8>) {
        let reader = self
            .reader
            .take()
            .expect("incoming chunked body retains its reader");
        self.buffer.drain(..self.position);
        (reader, self.buffer)
    }

    fn compact_buffer_if_needed(&mut self) {
        if self.position == self.buffer.len() {
            self.buffer.clear();
            self.position = 0;
        } else if self.position > 8 * 1024 || self.position > self.buffer.len() / 2 {
            self.buffer.drain(..self.position);
            self.position = 0;
        }
    }

    fn poll_read_more_sized(
        &mut self,
        task: &mut Context<'_>,
        max_read: usize,
    ) -> Poll<Result<(), RequestBodyStreamError>> {
        self.compact_buffer_if_needed();
        let max_read = max_read.min(self.read_buffer.len());
        debug_assert!(max_read > 0, "decoder only requests nonempty reads");
        let Some(mut reader) = self.reader.take() else {
            self.decoder.state = ChunkedState::Error;
            return Poll::Ready(Err(RequestBodyStreamError::ConnectionClosed));
        };
        let result = {
            let mut buffer = asupersync::io::ReadBuf::new(&mut self.read_buffer[..max_read]);
            match Pin::new(&mut reader).poll_read(task, &mut buffer) {
                Poll::Ready(Ok(())) => Poll::Ready(Ok(buffer.filled().len())),
                Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                Poll::Pending => Poll::Pending,
            }
        };
        // Retain the transport on every path, including EOF, error and pending.
        self.reader = Some(reader);
        match result {
            Poll::Ready(Ok(0)) => {
                self.decoder.state = ChunkedState::Error;
                Poll::Ready(Err(RequestBodyStreamError::ConnectionClosed))
            }
            Poll::Ready(Ok(count)) => {
                self.buffer.extend_from_slice(&self.read_buffer[..count]);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => {
                self.decoder.state = ChunkedState::Error;
                Poll::Ready(Err(RequestBodyStreamError::Io(error.to_string())))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_next_inner(
        &mut self,
        task: &mut Context<'_>,
    ) -> Poll<Option<Result<Vec<u8>, RequestBodyStreamError>>> {
        self.needs_wake = false;
        if let Some(error) = self.pending_error.take() {
            return Poll::Ready(Some(Err(error)));
        }
        if matches!(
            self.decoder.state,
            ChunkedState::Complete | ChunkedState::Error
        ) {
            return Poll::Ready(None);
        }

        // Metadata-only input must also give the timeout/cancellation future a
        // chance to run, even when every underlying read is immediately ready.
        for _ in 0..64 {
            match self
                .decoder
                .step(&self.buffer[self.position..], self.chunk_size)
            {
                Ok(ChunkedStep::Skip(count)) => {
                    self.position += count;
                    if self.decoder.is_complete()
                        && let Some(target) = self.trailer_target.take()
                        && !self.trailers.is_empty()
                    {
                        let _ = target.set(std::mem::take(&mut self.trailers));
                    }
                }
                Ok(ChunkedStep::Trailer { count, colon }) => {
                    if self.trailer_target.is_some() {
                        let line = &self.buffer[self.position..self.position + count - 2];
                        append_trailer(&mut self.trailers, line, colon);
                    }
                    self.position += count;
                }
                Ok(ChunkedStep::Data(count)) => {
                    let data = self.buffer[self.position..self.position + count].to_vec();
                    self.position += count;
                    return Poll::Ready(Some(Ok(data)));
                }
                Ok(ChunkedStep::Complete) => return Poll::Ready(None),
                Ok(ChunkedStep::NeedMore(wanted)) => {
                    match self.poll_read_more_sized(task, wanted) {
                        Poll::Ready(Ok(())) => {}
                        Poll::Ready(Err(error)) => return Poll::Ready(Some(Err(error))),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Err(error) => return Poll::Ready(Some(Err(Self::body_error(error)))),
            }
        }
        // The last permitted read may have received the terminal CRLF.
        // Record arrival before yielding so a simultaneous deadline cannot
        // mistake slow consumption of complete buffered framing for slow I/O.
        match self.decoder.buffered_status(&self.buffer[self.position..]) {
            Ok(complete) => self.fully_buffered |= complete,
            Err(error) => {
                self.decoder.state = ChunkedState::Error;
                return Poll::Ready(Some(Err(Self::body_error(error))));
            }
        }
        self.needs_wake = true;
        Poll::Pending
    }
}

impl<R> Stream for AsyncChunkedStream<R>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
{
    type Item = Result<Vec<u8>, RequestBodyStreamError>;

    fn poll_next(mut self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let result = self.poll_next_inner(task);
        if std::mem::take(&mut self.needs_wake) {
            task.waker().wake_by_ref();
        }
        result
    }
}

/// Create a streaming body from a Content-Length body.
///
/// Returns a `fastapi_core::Body::Stream` that yields chunks from the given
/// initial buffer and async reader.
///
/// # Arguments
///
/// * `initial_buffer` - Any bytes already buffered by the parser
/// * `reader` - The async reader for remaining bytes
/// * `content_length` - Expected total body size
/// * `config` - Streaming configuration
pub fn create_content_length_stream<R>(
    initial_buffer: Vec<u8>,
    reader: R,
    content_length: usize,
    config: &StreamingBodyConfig,
) -> fastapi_core::Body
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
{
    let stream = AsyncContentLengthStream::new(initial_buffer, reader, content_length, config);
    fastapi_core::Body::streaming_with_size(stream, content_length)
}

/// Create a streaming body from a chunked transfer-encoded body.
///
/// Returns a `fastapi_core::Body::Stream` that yields decoded chunks.
///
/// # Arguments
///
/// * `initial_buffer` - Any bytes already buffered by the parser
/// * `reader` - The async reader for remaining bytes
/// * `config` - Streaming configuration
pub fn create_chunked_stream<R>(
    initial_buffer: Vec<u8>,
    reader: R,
    config: &StreamingBodyConfig,
) -> fastapi_core::Body
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
{
    let stream = AsyncChunkedStream::new(initial_buffer, reader, config);
    fastapi_core::Body::streaming(stream)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h2_body_delivers_prefix_before_end_and_reclaims_only_consumed_payload() {
        let (owner, body) = H2IncomingBodyOwner::new(Some(6));
        let (mut stream, length) = body.into_stream().unwrap();
        assert_eq!(length, Some(6));
        let mut task = Context::from_waker(Waker::noop());
        assert!(stream.as_mut().poll_next(&mut task).is_pending());
        owner.push(b"abc");
        assert_eq!(owner.take_released(&task), 0);
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Ok(bytes))) if bytes == b"abc"
        ));
        assert_eq!(owner.take_released(&task), 3);
        assert_eq!(owner.take_released(&task), 0);
        assert!(stream.as_mut().poll_next(&mut task).is_pending());
        owner.push(b"def");
        owner.complete();
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Ok(bytes))) if bytes == b"def"
        ));
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(None)
        ));
        assert_eq!(owner.take_released(&task), 3);
    }

    #[test]
    fn h2_body_coalesces_tiny_frames_and_never_yields_empty_data() {
        let (owner, body) = H2IncomingBodyOwner::new(None);
        let (mut stream, _) = body.into_stream().unwrap();
        let mut task = Context::from_waker(Waker::noop());
        owner.push(b"");
        assert!(stream.as_mut().poll_next(&mut task).is_pending());
        for _ in 0..65_535 {
            owner.push(b"x");
        }
        assert_eq!(owner.state.lock().unwrap().chunks.len(), 4);
        let mut received = 0;
        for expected in [16_384, 16_384, 16_384, 16_383] {
            let Poll::Ready(Some(Ok(bytes))) = stream.as_mut().poll_next(&mut task) else {
                panic!("expected queued DATA");
            };
            assert_eq!(bytes, vec![b'x'; expected]);
            received += bytes.len();
        }
        assert_eq!(received, 65_535);
        assert_eq!(owner.take_released(&task), received);
        assert!(stream.as_mut().poll_next(&mut task).is_pending());
        owner.complete();
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(None)
        ));
    }

    #[test]
    fn h2_body_revocation_drops_queued_data_and_preserves_first_failure() {
        let (owner, body) = H2IncomingBodyOwner::new(None);
        let (mut escaped, _) = body.into_stream().unwrap();
        let mut task = Context::from_waker(Waker::noop());
        owner.push(b"undelivered");
        let error = RequestBodyStreamError::InvalidFraming("short upload".to_owned());
        owner.fail(error.clone());
        owner.fail(RequestBodyStreamError::ConnectionClosed);
        assert_eq!(owner.take_released(&task), 11);
        drop(owner);
        assert!(matches!(
            escaped.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Err(actual))) if actual == error
        ));
        assert!(matches!(
            escaped.as_mut().poll_next(&mut task),
            Poll::Ready(None)
        ));
    }

    #[test]
    fn h2_body_owner_drop_revokes_even_completed_but_unconsumed_uploads() {
        for completed in [false, true] {
            let (owner, body) = H2IncomingBodyOwner::new(Some(1));
            let (mut escaped, _) = body.into_stream().unwrap();
            owner.push(b"x");
            if completed {
                owner.complete();
            }
            drop(owner);
            let mut task = Context::from_waker(Waker::noop());
            assert!(matches!(
                escaped.as_mut().poll_next(&mut task),
                Poll::Ready(Some(Err(RequestBodyStreamError::ConnectionClosed)))
            ));
            assert!(matches!(
                escaped.as_mut().poll_next(&mut task),
                Poll::Ready(None)
            ));
        }
    }

    #[test]
    fn h2_body_consumer_drop_reclaims_queued_and_later_discarded_payload() {
        let (owner, body) = H2IncomingBodyOwner::new(None);
        let task = Context::from_waker(Waker::noop());
        owner.push(b"abc");
        drop(body);
        assert_eq!(owner.take_released(&task), 3);
        owner.push(b"later");
        assert_eq!(owner.take_released(&task), 5);
        assert_eq!(owner.state.lock().unwrap().queued, 0);
        assert!(owner.state.lock().unwrap().chunks.is_empty());
    }

    #[test]
    fn h2_body_releases_registered_task_wakers_on_completion_and_revocation() {
        struct WakeCounter;
        impl std::task::Wake for WakeCounter {
            fn wake(self: Arc<Self>) {}
        }
        for completed in [false, true] {
            let (owner, body) = H2IncomingBodyOwner::new(None);
            let (mut stream, _) = body.into_stream().unwrap();
            let counter = Arc::new(WakeCounter);
            let waker = Waker::from(Arc::clone(&counter));
            let mut task = Context::from_waker(&waker);
            assert_eq!(owner.take_released(&task), 0);
            assert!(stream.as_mut().poll_next(&mut task).is_pending());
            assert_eq!(Arc::strong_count(&counter), 4);
            if completed {
                owner.complete();
            }
            drop(owner);
            assert_eq!(Arc::strong_count(&counter), 2);
        }
    }

    // ========================================================================
    // BodyConfig Tests
    // ========================================================================

    #[test]
    fn body_config_defaults() {
        let config = BodyConfig::default();
        assert_eq!(config.max_size(), DEFAULT_MAX_BODY_SIZE);
        assert_eq!(config.initial_capacity(), 4096);
    }

    #[test]
    fn body_config_custom() {
        let config = BodyConfig::new()
            .with_max_size(2048)
            .with_initial_capacity(1024);
        assert_eq!(config.max_size(), 2048);
        assert_eq!(config.initial_capacity(), 1024);
    }

    // ========================================================================
    // Content-Length Reader Tests
    // ========================================================================

    #[test]
    fn content_length_basic() {
        let body = b"Hello, World!";
        let config = BodyConfig::default();
        let mut reader = ContentLengthReader::new(body, body.len(), &config).unwrap();

        assert_eq!(reader.length(), 13);
        assert_eq!(reader.remaining(), 13);
        assert!(!reader.is_complete());

        let result = reader.read_all().unwrap();
        assert_eq!(result, b"Hello, World!");
        assert!(reader.is_complete());
    }

    #[test]
    fn content_length_zero() {
        let body = b"";
        let config = BodyConfig::default();
        let mut reader = ContentLengthReader::new(body, 0, &config).unwrap();

        assert_eq!(reader.length(), 0);
        assert!(reader.is_complete());

        let result = reader.read_all().unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn content_length_too_large() {
        let body = b"small";
        let config = BodyConfig::new().with_max_size(3);
        let result = ContentLengthReader::new(body, 100, &config);

        assert!(matches!(
            result,
            Err(BodyError::TooLarge { size: 100, max: 3 })
        ));
    }

    #[test]
    fn content_length_incomplete() {
        let body = b"Hello";
        let config = BodyConfig::default();
        let mut reader = ContentLengthReader::new(body, 10, &config).unwrap();

        let result = reader.read_all();
        assert!(matches!(
            result,
            Err(BodyError::Incomplete {
                received: 5,
                expected: Some(10)
            })
        ));
    }

    #[test]
    fn content_length_borrowed() {
        let body = b"Hello, World!";
        let config = BodyConfig::default();
        let reader = ContentLengthReader::new(body, body.len(), &config).unwrap();

        let borrowed = reader.read_all_borrowed().unwrap();
        assert_eq!(borrowed, body);
        // Verify it's the same memory location (zero-copy)
        assert_eq!(borrowed.as_ptr(), body.as_ptr());
    }

    #[test]
    fn content_length_incremental_read() {
        let body = b"Hello, World!";
        let config = BodyConfig::default();
        let mut reader = ContentLengthReader::new(body, body.len(), &config).unwrap();

        let mut buf = [0u8; 5];

        // First read
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(n, 5);
        assert_eq!(&buf[..n], b"Hello");
        assert_eq!(reader.remaining(), 8);

        // Second read
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(n, 5);
        assert_eq!(&buf[..n], b", Wor");
        assert_eq!(reader.remaining(), 3);

        // Third read
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(n, 3);
        assert_eq!(&buf[..n], b"ld!");
        assert!(reader.is_complete());

        // No more data
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(n, 0);
    }

    // ========================================================================
    // Chunked Encoding Tests
    // ========================================================================

    #[test]
    fn chunked_single_chunk() {
        let body = b"5\r\nHello\r\n0\r\n\r\n";
        let config = BodyConfig::default();
        let mut reader = ChunkedReader::new(body, &config);

        let result = reader.decode_all().unwrap();
        assert_eq!(result, b"Hello");
        assert!(reader.is_complete());
    }

    #[test]
    fn chunked_multiple_chunks() {
        let body = b"5\r\nHello\r\n7\r\n, World\r\n1\r\n!\r\n0\r\n\r\n";
        let config = BodyConfig::default();
        let mut reader = ChunkedReader::new(body, &config);

        let result = reader.decode_all().unwrap();
        assert_eq!(result, b"Hello, World!");
        assert!(reader.is_complete());
    }

    #[test]
    fn chunked_empty() {
        let body = b"0\r\n\r\n";
        let config = BodyConfig::default();
        let mut reader = ChunkedReader::new(body, &config);

        let result = reader.decode_all().unwrap();
        assert!(result.is_empty());
        assert!(reader.is_complete());
    }

    #[test]
    fn chunked_with_extension() {
        // Chunk extensions should be ignored
        let body = b"5;ext=value\r\nHello\r\n0\r\n\r\n";
        let config = BodyConfig::default();
        let mut reader = ChunkedReader::new(body, &config);

        let result = reader.decode_all().unwrap();
        assert_eq!(result, b"Hello");
    }

    #[test]
    fn chunked_with_trailers() {
        let body = b"5\r\nHello\r\n0\r\nX-Checksum: value\r\n\r\n";
        let config = BodyConfig::default();
        let mut reader = ChunkedReader::new(body, &config);

        let result = reader.decode_all().unwrap();
        assert_eq!(result, b"Hello");
        assert!(reader.is_complete());
    }

    #[test]
    fn chunked_hex_sizes() {
        // Test various hex chunk sizes
        let body = b"a\r\n0123456789\r\nF\r\n0123456789ABCDE\r\n0\r\n\r\n";
        let config = BodyConfig::default();
        let mut reader = ChunkedReader::new(body, &config);

        let result = reader.decode_all().unwrap();
        assert_eq!(result.len(), 10 + 15); // a=10, F=15
    }

    #[test]
    fn chunked_too_large() {
        let body = b"10\r\n0123456789ABCDEF\r\n0\r\n\r\n"; // 16 bytes
        let config = BodyConfig::new().with_max_size(10);
        let mut reader = ChunkedReader::new(body, &config);

        let result = reader.decode_all();
        assert!(matches!(
            result,
            Err(BodyError::TooLarge { size: 16, max: 10 })
        ));
    }

    #[test]
    fn chunked_invalid_size() {
        let body = b"xyz\r\nHello\r\n0\r\n\r\n";
        let config = BodyConfig::default();
        let mut reader = ChunkedReader::new(body, &config);

        let result = reader.decode_all();
        assert!(matches!(
            result,
            Err(BodyError::InvalidChunkedEncoding { detail: _ })
        ));
    }

    #[test]
    fn chunked_missing_crlf() {
        let body = b"5\r\nHelloX0\r\n\r\n"; // Missing CRLF after data
        let config = BodyConfig::default();
        let mut reader = ChunkedReader::new(body, &config);

        let result = reader.decode_all();
        assert!(matches!(
            result,
            Err(BodyError::InvalidChunkedEncoding {
                detail: "expected CRLF after chunk data"
            })
        ));
    }

    #[test]
    fn chunked_incomplete() {
        let body = b"5\r\nHel"; // Incomplete chunk data
        let config = BodyConfig::default();
        let mut reader = ChunkedReader::new(body, &config);

        let result = reader.decode_all();
        assert!(matches!(result, Err(BodyError::Incomplete { .. })));
    }

    // ========================================================================
    // parse_body Tests
    // ========================================================================

    #[test]
    fn parse_body_none() {
        let config = BodyConfig::default();
        let result = parse_body(b"ignored", BodyLength::None, &config).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn parse_body_content_length() {
        let config = BodyConfig::default();
        let result = parse_body(b"Hello, World!", BodyLength::ContentLength(13), &config).unwrap();
        assert_eq!(result.unwrap(), b"Hello, World!");
    }

    #[test]
    fn parse_body_content_length_zero() {
        let config = BodyConfig::default();
        let result = parse_body(b"", BodyLength::ContentLength(0), &config).unwrap();
        assert_eq!(result.unwrap(), b"");
    }

    #[test]
    fn parse_body_chunked() {
        let config = BodyConfig::default();
        let result = parse_body(b"5\r\nHello\r\n0\r\n\r\n", BodyLength::Chunked, &config).unwrap();
        assert_eq!(result.unwrap(), b"Hello");
    }

    #[test]
    fn parse_body_with_consumed_content_length() {
        let config = BodyConfig::default();
        let (body, consumed) =
            parse_body_with_consumed(b"Hello, World!", BodyLength::ContentLength(13), &config)
                .unwrap();
        assert_eq!(body.unwrap(), b"Hello, World!");
        assert_eq!(consumed, 13);
    }

    #[test]
    fn parse_body_with_consumed_chunked() {
        let config = BodyConfig::default();
        let (body, consumed) =
            parse_body_with_consumed(b"5\r\nHello\r\n0\r\n\r\n", BodyLength::Chunked, &config)
                .unwrap();
        assert_eq!(body.unwrap(), b"Hello");
        assert_eq!(consumed, 15);
    }

    // ========================================================================
    // validate_content_length Tests
    // ========================================================================

    #[test]
    fn validate_content_length_ok() {
        let config = BodyConfig::new().with_max_size(1000);
        assert!(validate_content_length(500, &config).is_ok());
        assert!(validate_content_length(1000, &config).is_ok());
    }

    #[test]
    fn validate_content_length_too_large() {
        let config = BodyConfig::new().with_max_size(1000);
        let result = validate_content_length(1001, &config);
        assert!(matches!(
            result,
            Err(BodyError::TooLarge {
                size: 1001,
                max: 1000
            })
        ));
    }

    // ========================================================================
    // BodyError Tests
    // ========================================================================

    #[test]
    fn body_error_display() {
        let err = BodyError::TooLarge {
            size: 2000,
            max: 1000,
        };
        assert_eq!(
            format!("{err}"),
            "body too large: 2000 bytes exceeds limit of 1000"
        );

        let err = BodyError::InvalidChunkedEncoding {
            detail: "bad format",
        };
        assert_eq!(format!("{err}"), "invalid chunked encoding: bad format");

        let err = BodyError::Incomplete {
            received: 50,
            expected: Some(100),
        };
        assert_eq!(
            format!("{err}"),
            "incomplete body: received 50 of 100 bytes"
        );

        let err = BodyError::UnexpectedEof;
        assert_eq!(format!("{err}"), "unexpected end of body");
    }

    // ========================================================================
    // StreamingBodyConfig Tests
    // ========================================================================

    #[test]
    fn streaming_body_config_defaults() {
        let config = StreamingBodyConfig::default();
        assert_eq!(config.streaming_threshold, DEFAULT_STREAMING_THRESHOLD);
        assert_eq!(config.chunk_size, 8 * 1024);
        assert_eq!(config.max_size, DEFAULT_MAX_BODY_SIZE);
    }

    #[test]
    fn streaming_body_config_custom() {
        let config = StreamingBodyConfig::new()
            .with_streaming_threshold(1024)
            .with_chunk_size(4096)
            .with_max_size(10_000);
        assert_eq!(config.streaming_threshold, 1024);
        assert_eq!(config.chunk_size, 4096);
        assert_eq!(config.max_size, 10_000);
    }

    #[test]
    fn streaming_body_config_minimum_chunk_size() {
        let config = StreamingBodyConfig::new().with_chunk_size(0);
        // Should be clamped to minimum of 1 byte
        assert_eq!(config.chunk_size, 1);
    }

    #[test]
    fn streaming_body_config_should_stream() {
        let config = StreamingBodyConfig::new().with_streaming_threshold(1000);
        assert!(!config.should_stream(500));
        assert!(!config.should_stream(1000));
        assert!(config.should_stream(1001));
        assert!(config.should_stream(10000));
    }

    // ========================================================================
    // AsyncContentLengthStream Tests
    // ========================================================================

    #[test]
    fn incoming_body_recovers_pipeline_bytes_without_reading_the_next_request() {
        use std::io::Cursor;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::Wake;

        struct WakeCount(AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let config = StreamingBodyConfig::new().with_chunk_size(2);
        let (mut owner, body) = IncomingBodyOwner::content_length(
            b"abcGET /next HTTP/1.1\r\n".to_vec(),
            Cursor::new(b"untouched socket bytes".to_vec()),
            3,
            &config,
        );
        let (mut stream, size) = body.into_stream().unwrap();
        assert_eq!(size, Some(3));
        let wakes = Arc::new(WakeCount(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);
        assert!(owner.poll_finished(&mut task).is_pending());
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Ok(bytes))) if bytes == b"ab"
        ));
        assert!(!owner.is_complete());
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Ok(bytes))) if bytes == b"c"
        ));
        // Completion must not require the application to ask for another chunk.
        assert!(owner.is_complete());
        assert!(owner.poll_finished(&mut task).is_ready());
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);

        let parts = owner.finish().unwrap();
        assert!(parts.complete);
        assert_eq!(parts.error, None);
        assert_eq!(parts.unread, b"GET /next HTTP/1.1\r\n");
        assert_eq!(parts.reader.position(), 0);
        assert!(owner.finish().is_none());
        // A retained application handle can never read the recovered tail.
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Err(RequestBodyStreamError::ConnectionClosed)))
        ));
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(None)
        ));
    }

    struct IncomingProbeReader {
        bytes: Vec<u8>,
        position: usize,
        available: Arc<std::sync::atomic::AtomicUsize>,
        drops: Arc<std::sync::atomic::AtomicUsize>,
        fail: bool,
        eof: bool,
    }

    impl AsyncRead for IncomingProbeReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _task: &mut Context<'_>,
            buffer: &mut asupersync::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.fail {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "scripted upload failure",
                )));
            }
            let end = self
                .available
                .load(std::sync::atomic::Ordering::SeqCst)
                .min(self.bytes.len());
            let count = end.saturating_sub(self.position).min(buffer.remaining());
            if count == 0 && !self.eof {
                return Poll::Pending;
            }
            buffer.put_slice(&self.bytes[self.position..self.position + count]);
            self.position += count;
            Poll::Ready(Ok(()))
        }
    }

    impl Drop for IncomingProbeReader {
        fn drop(&mut self) {
            self.drops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn incoming_body_cancellation_retains_progress_and_never_overreads() {
        use std::future::{Future, poll_fn};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let available = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let reader = IncomingProbeReader {
            bytes: b"bcNEXT".to_vec(),
            position: 0,
            available: Arc::clone(&available),
            drops: Arc::clone(&drops),
            fail: false,
            eof: false,
        };
        let (mut owner, body) = IncomingBodyOwner::content_length(
            b"a".to_vec(),
            reader,
            3,
            &StreamingBodyConfig::new(),
        );
        let (mut stream, _) = body.into_stream().unwrap();
        let mut task = Context::from_waker(Waker::noop());
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Ok(bytes))) if bytes == b"a"
        ));
        {
            let mut read = Box::pin(poll_fn(|task| stream.as_mut().poll_next(task)));
            assert!(read.as_mut().poll(&mut task).is_pending());
        }
        assert!(!owner.is_complete());
        available.store(6, Ordering::SeqCst);
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Ok(bytes))) if bytes == b"bc"
        ));
        let parts = owner.finish().unwrap();
        assert!(parts.complete);
        assert_eq!(parts.reader.position, 2);
        assert!(parts.unread.is_empty());
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(parts);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn incoming_body_finalization_wakes_escaped_stream_and_releases_reader() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::Wake;

        struct WakeCount(AtomicUsize);

        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        for recover in [false, true] {
            let drops = Arc::new(AtomicUsize::new(0));
            let reader = IncomingProbeReader {
                bytes: b"unread".to_vec(),
                position: 0,
                available: Arc::new(AtomicUsize::new(0)),
                drops: Arc::clone(&drops),
                fail: false,
                eof: false,
            };
            let (mut owner, body) = IncomingBodyOwner::content_length(
                Vec::new(),
                reader,
                6,
                &StreamingBodyConfig::new(),
            );
            let (mut escaped, _) = body.into_stream().unwrap();
            let wake_count = Arc::new(WakeCount(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&wake_count));
            let mut task = Context::from_waker(&waker);
            assert!(escaped.as_mut().poll_next(&mut task).is_pending());
            if recover {
                let parts = owner.finish().unwrap();
                assert!(!parts.complete);
                assert_eq!(drops.load(Ordering::SeqCst), 0);
                drop(parts);
            } else {
                drop(owner);
            }
            assert_eq!(wake_count.0.load(Ordering::SeqCst), 1);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            assert!(matches!(
                escaped.as_mut().poll_next(&mut task),
                Poll::Ready(Some(Err(RequestBodyStreamError::ConnectionClosed)))
            ));
            drop(escaped);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn incoming_body_keeps_failure_and_reader_until_owner_finalization() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for fail in [false, true] {
            let drops = Arc::new(AtomicUsize::new(0));
            let reader = IncomingProbeReader {
                bytes: Vec::new(),
                position: 0,
                available: Arc::new(AtomicUsize::new(0)),
                drops: Arc::clone(&drops),
                fail,
                eof: true,
            };
            let (mut owner, body) = IncomingBodyOwner::content_length(
                Vec::new(),
                reader,
                1,
                &StreamingBodyConfig::new(),
            );
            let (mut stream, _) = body.into_stream().unwrap();
            let mut task = Context::from_waker(Waker::noop());
            assert!(owner.poll_finished(&mut task).is_pending());
            let Poll::Ready(Some(Err(error))) = stream.as_mut().poll_next(&mut task) else {
                panic!("expected terminal upload error");
            };
            if fail {
                assert!(
                    matches!(&error, RequestBodyStreamError::Io(message) if message.contains("scripted upload failure"))
                );
            } else {
                assert_eq!(error, RequestBodyStreamError::ConnectionClosed);
            }
            assert_eq!(owner.error(), Some(error.clone()));
            assert!(owner.poll_finished(&mut task).is_ready());
            assert!(!owner.is_complete());
            assert_eq!(drops.load(Ordering::SeqCst), 0);
            let parts = owner.finish().unwrap();
            assert!(!parts.complete);
            assert_eq!(parts.error, Some(error));
            drop(parts);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn incoming_body_limit_is_terminal_and_zero_chunk_config_makes_progress() {
        use std::io::Cursor;

        let config = StreamingBodyConfig::new().with_max_size(2);
        let (mut owner, body) = IncomingBodyOwner::content_length(
            b"abc".to_vec(),
            Cursor::new(Vec::<u8>::new()),
            3,
            &config,
        );
        let (mut stream, _) = body.into_stream().unwrap();
        let mut task = Context::from_waker(Waker::noop());
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Ok(bytes))) if bytes == b"ab"
        ));
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Err(RequestBodyStreamError::TooLarge {
                received: 3,
                max: 2
            })))
        ));
        assert!(!owner.finish().unwrap().complete);

        let mut config = StreamingBodyConfig::new();
        config.chunk_size = 0; // Public fields must not allow a false successful EOF.
        let (mut owner, body) =
            IncomingBodyOwner::content_length(Vec::new(), Cursor::new(b"abc".to_vec()), 3, &config);
        let (mut stream, _) = body.into_stream().unwrap();
        for byte in b"abc" {
            assert!(matches!(
                stream.as_mut().poll_next(&mut task),
                Poll::Ready(Some(Ok(bytes))) if bytes == [*byte]
            ));
        }
        assert!(owner.finish().unwrap().complete);
    }

    #[test]
    fn async_content_length_stream_from_buffer() {
        use std::task::Waker;

        fn noop_waker() -> Waker {
            Waker::noop().clone()
        }

        // Create a mock reader that won't be used (buffer is complete)
        struct EmptyReader;
        impl AsyncRead for EmptyReader {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut asupersync::io::ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let buffer = b"Hello, World!".to_vec();
        let config = StreamingBodyConfig::new().with_chunk_size(5);
        let mut stream = AsyncContentLengthStream::new(buffer, EmptyReader, 13, &config);

        assert_eq!(stream.expected_size(), 13);
        assert_eq!(stream.bytes_read(), 0);
        assert_eq!(stream.remaining(), 13);

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        // First chunk: "Hello"
        let result = Pin::new(&mut stream).poll_next(&mut cx);
        match result {
            Poll::Ready(Some(Ok(chunk))) => {
                assert_eq!(chunk, b"Hello");
            }
            _ => panic!("expected chunk"),
        }
        assert_eq!(stream.bytes_read(), 5);

        // Second chunk: ", Wor"
        let result = Pin::new(&mut stream).poll_next(&mut cx);
        match result {
            Poll::Ready(Some(Ok(chunk))) => {
                assert_eq!(chunk, b", Wor");
            }
            _ => panic!("expected chunk"),
        }

        // Third chunk: "ld!"
        let result = Pin::new(&mut stream).poll_next(&mut cx);
        match result {
            Poll::Ready(Some(Ok(chunk))) => {
                assert_eq!(chunk, b"ld!");
            }
            _ => panic!("expected chunk"),
        }

        // End of stream
        let result = Pin::new(&mut stream).poll_next(&mut cx);
        assert!(matches!(result, Poll::Ready(None)));
        assert!(stream.is_complete());
    }

    #[test]
    fn async_content_length_stream_enforces_max_size() {
        use std::io::Cursor;
        use std::task::Waker;

        fn noop_waker() -> Waker {
            Waker::noop().clone()
        }

        let initial = b"123456".to_vec();
        let reader = Cursor::new(b"abcdef".to_vec());
        let config = StreamingBodyConfig::new()
            .with_chunk_size(8)
            .with_max_size(10);
        let mut stream = AsyncContentLengthStream::new(initial, reader, 12, &config);

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        // First 6 bytes come from initial buffer.
        let result = Pin::new(&mut stream).poll_next(&mut cx);
        match result {
            Poll::Ready(Some(Ok(chunk))) => assert_eq!(chunk, b"123456"),
            _ => panic!("expected initial chunk"),
        }

        // Stream can still emit bytes up to max_size.
        let result = Pin::new(&mut stream).poll_next(&mut cx);
        match result {
            Poll::Ready(Some(Ok(chunk))) => assert_eq!(chunk, b"abcd"),
            _ => panic!("expected bounded reader chunk"),
        }

        // Next poll must fail because body is larger than max_size.
        let result = Pin::new(&mut stream).poll_next(&mut cx);
        match result {
            Poll::Ready(Some(Err(RequestBodyStreamError::TooLarge { received, max }))) => {
                assert_eq!(received, 11);
                assert_eq!(max, 10);
            }
            _ => panic!("expected TooLarge error, got {:?}", result),
        }
    }

    // ========================================================================
    // AsyncChunkedStream Tests
    // ========================================================================

    #[test]
    fn async_chunked_stream_simple() {
        use std::task::Waker;

        fn noop_waker() -> Waker {
            Waker::noop().clone()
        }

        struct EmptyReader;
        impl AsyncRead for EmptyReader {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut asupersync::io::ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        // Complete chunked body in buffer: "Hello" in chunked encoding
        let buffer = b"5\r\nHello\r\n0\r\n\r\n".to_vec();
        let config = StreamingBodyConfig::new().with_chunk_size(1024);
        let mut stream = AsyncChunkedStream::new(buffer, EmptyReader, &config);

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        // First chunk: "Hello"
        let result = Pin::new(&mut stream).poll_next(&mut cx);
        match result {
            Poll::Ready(Some(Ok(chunk))) => {
                assert_eq!(chunk, b"Hello");
            }
            _ => panic!("expected chunk, got {:?}", result),
        }

        // Note: Need to poll again to process CRLF and next chunk size
        // The implementation returns Pending after transition, then processes on next poll
        let result = Pin::new(&mut stream).poll_next(&mut cx);
        // Should be complete (0\r\n\r\n)
        assert!(matches!(result, Poll::Ready(None)));
        assert!(stream.is_complete());
    }

    #[test]
    fn async_chunked_stream_multiple_chunks() {
        use std::task::Waker;

        fn noop_waker() -> Waker {
            Waker::noop().clone()
        }

        struct EmptyReader;
        impl AsyncRead for EmptyReader {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut asupersync::io::ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        // "Hello, World!" in chunked encoding
        let buffer = b"5\r\nHello\r\n8\r\n, World!\r\n0\r\n\r\n".to_vec();
        let config = StreamingBodyConfig::new();
        let mut stream = AsyncChunkedStream::new(buffer, EmptyReader, &config);

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        // Collect all chunks
        let mut collected = Vec::new();
        loop {
            match Pin::new(&mut stream).poll_next(&mut cx) {
                Poll::Ready(Some(Ok(chunk))) => collected.extend_from_slice(&chunk),
                Poll::Ready(Some(Err(e))) => panic!("unexpected error: {e}"),
                Poll::Ready(None) => break,
                Poll::Pending => {} // Continue processing
            }
        }

        assert_eq!(collected, b"Hello, World!");
    }
    fn collect_chunked_test_stream<S>(
        mut stream: Pin<&mut S>,
    ) -> Result<Vec<u8>, RequestBodyStreamError>
    where
        S: Stream<Item = Result<Vec<u8>, RequestBodyStreamError>> + ?Sized,
    {
        let mut task = Context::from_waker(Waker::noop());
        let mut output = Vec::new();
        for _ in 0..100_000 {
            match stream.as_mut().poll_next(&mut task) {
                Poll::Ready(Some(Ok(bytes))) => output.extend_from_slice(&bytes),
                Poll::Ready(Some(Err(error))) => return Err(error),
                Poll::Ready(None) => return Ok(output),
                Poll::Pending => {}
            }
        }
        panic!("chunked test stream failed to make bounded progress");
    }

    #[test]
    fn chunked_shared_grammar_accepts_extensions_and_preserves_pipeline() {
        use std::io::Cursor;

        let bodies: &[&[u8]] = &[
            b"1 ; flag ; name = token\r\na\r\n0\r\n\r\n",
            b"1;name=\"quoted\\\"value\\\\tail\";empty=\"\"\r\na\r\n0;end=yes\r\n\r\n",
            b"1\t;\tname\t=\t\"tab\tand\x80\\\x81\"\r\na\r\n0\r\nX-Trace: \tvalue\x80\r\n\r\n",
        ];
        for wire in bodies {
            let mut input = wire.to_vec();
            input.extend_from_slice(b"GET /next HTTP/1.1\r\n\r\n");
            let mut reader = ChunkedReader::new(&input, &BodyConfig::new().with_max_size(1));
            assert_eq!(reader.decode_all().unwrap(), b"a");
            assert_eq!(reader.bytes_consumed(), wire.len());
            assert!(
                AsyncChunkedStream::try_new(
                    input.clone(),
                    Cursor::new(Vec::<u8>::new()),
                    &StreamingBodyConfig::new().with_max_size(1),
                )
                .is_ok()
            );

            let mut stream = AsyncChunkedStream::new(
                input,
                Cursor::new(Vec::<u8>::new()),
                &StreamingBodyConfig::new().with_max_size(1),
            );
            assert!(stream.is_fully_buffered());
            assert_eq!(
                collect_chunked_test_stream(Pin::new(&mut stream)).unwrap(),
                b"a"
            );
            assert!(stream.is_complete());
            let (socket, unread) = stream.into_parts();
            assert_eq!(socket.position(), 0);
            assert_eq!(unread, b"GET /next HTTP/1.1\r\n\r\n");
        }
    }

    #[test]
    fn chunked_shared_grammar_rejects_malformed_extensions_and_trailers() {
        use std::io::Cursor;

        let malformed: &[&[u8]] = &[
            b"+1\r\na\r\n0\r\n\r\n",
            b" 1\r\na\r\n0\r\n\r\n",
            b"1 \r\na\r\n0\r\n\r\n",
            b"1;\r\na\r\n0\r\n\r\n",
            b"1;=value\r\na\r\n0\r\n\r\n",
            b"1;name=\r\na\r\n0\r\n\r\n",
            b"1;name=\"unterminated\r\na\r\n0\r\n\r\n",
            b"1;name=\"bad\\\x01\"\r\na\r\n0\r\n\r\n",
            b"1;name=\"bad\x7f\"\r\na\r\n0\r\n\r\n",
            b"1;name=not/value\r\na\r\n0\r\n\r\n",
            b"1;name=\x80\r\na\r\n0\r\n\r\n",
            b"1\n\r\na\r\n0\r\n\r\n",
            b"1\rX\r\na\r\n0\r\n\r\n",
            b"1\r\naX\n0\r\n\r\n",
            b"0\r\nmissing-colon\r\n\r\n",
            b"0\r\n folded: value\r\n\r\n",
            b"0\r\nBad Name: value\r\n\r\n",
            b"0\r\nX-Trace: bad\x00value\r\n\r\n",
            b"0\r\nContent-Length: 1\r\n\r\n",
            b"0\r\ntRaNsFeR-EnCoDiNg: chunked\r\n\r\n",
            b"0\r\nHost: attacker.invalid\r\n\r\n",
            b"0\r\nAuthorization: late\r\n\r\n",
            b"0\r\nTrailer: Content-Length\r\n\r\n",
        ];
        for wire in malformed {
            assert!(matches!(
                AsyncChunkedStream::try_new(
                    wire.to_vec(),
                    Cursor::new(Vec::<u8>::new()),
                    &StreamingBodyConfig::new(),
                ),
                Err(RequestBodyStreamError::InvalidFraming(_))
            ));
            let buffered = ChunkedReader::new(wire, &BodyConfig::new()).decode_all();
            assert!(
                matches!(&buffered, Err(BodyError::InvalidChunkedEncoding { .. })),
                "buffered accepted malformed framing {wire:?}: {buffered:?}"
            );
            for split in [0, wire.len() / 2, wire.len()] {
                let mut stream = AsyncChunkedStream::new(
                    wire[..split].to_vec(),
                    Cursor::new(wire[split..].to_vec()),
                    &StreamingBodyConfig::new(),
                );
                let result = collect_chunked_test_stream(Pin::new(&mut stream));
                assert!(
                    matches!(&result, Err(RequestBodyStreamError::InvalidFraming(_))),
                    "stream accepted malformed framing at split {split}: {wire:?}: {result:?}"
                );
                let mut task = Context::from_waker(Waker::noop());
                assert!(matches!(
                    Pin::new(&mut stream).poll_next(&mut task),
                    Poll::Ready(None)
                ));
            }
        }

        assert!(
            AsyncChunkedStream::try_new(
                b"1;tag=\"open".to_vec(),
                Cursor::new(Vec::<u8>::new()),
                &StreamingBodyConfig::new(),
            )
            .is_ok()
        );
        assert!(matches!(
            AsyncChunkedStream::try_new(
                b"3\r\n".to_vec(),
                Cursor::new(Vec::<u8>::new()),
                &StreamingBodyConfig::new().with_max_size(2),
            ),
            Err(RequestBodyStreamError::TooLarge {
                received: 3,
                max: 2
            })
        ));

        let overflow = format!("{:x}0\r\n", usize::MAX);
        assert!(matches!(
            ChunkedReader::new(overflow.as_bytes(), &BodyConfig::new()).decode_all(),
            Err(BodyError::InvalidChunkedEncoding { .. })
        ));
    }

    #[test]
    fn incoming_chunked_body_recovers_reader_and_pipeline_at_every_split() {
        use std::io::Cursor;

        let wire = b"3 ; tag = \"a\\\"b\"\r\nabc\r\n2\r\nde\r\n0;done=yes\r\nX-Trace: ok\r\n\r\n";
        let pipeline = b"GET /next HTTP/1.1\r\nHost: example.test\r\n\r\n";
        let mut input = wire.to_vec();
        input.extend_from_slice(pipeline);
        let config = StreamingBodyConfig::new()
            .with_chunk_size(2)
            .with_max_size(5);
        for split in 0..=input.len() {
            let mut request = fastapi_core::Request::new(fastapi_core::Method::Post, "/upload");
            let target = request.prepare_trailers();
            let handle = request.trailer_handle().unwrap();
            let (mut owner, body) = IncomingBodyOwner::chunked_with_trailers(
                input[..split].to_vec(),
                Cursor::new(input[split..].to_vec()),
                &config,
                wire.len(),
                &ParseLimits::default(),
                Some(target),
            );
            assert!(handle.get().is_none(), "a framing probe cannot publish trailers");
            assert_eq!(
                owner.is_fully_buffered(),
                split >= wire.len(),
                "split {split}"
            );
            let (mut stream, length) = body.into_stream().unwrap();
            assert_eq!(length, None);
            assert_eq!(
                collect_chunked_test_stream(stream.as_mut()).unwrap(),
                b"abcde"
            );
            assert!(owner.is_complete());
            assert!(owner.is_fully_buffered());
            assert_eq!(handle.get().unwrap().get("x-trace"), Some(b"ok".as_slice()));
            assert!(!request.headers().contains("x-trace"));

            let parts = owner.finish().unwrap();
            assert!(parts.complete);
            assert_eq!(parts.error, None);
            assert_eq!(
                parts.reader.position() as usize,
                wire.len().saturating_sub(split)
            );
            let mut recovered_pipeline = parts.unread;
            recovered_pipeline
                .extend_from_slice(&parts.reader.get_ref()[parts.reader.position() as usize..]);
            assert_eq!(recovered_pipeline, pipeline, "split {split}");
        }
    }

    #[test]
    fn partial_trailers_are_not_published_after_an_upload_error() {
        for ending in [b"Broken\r\n\r\n".as_slice(), b"\r"] {
            let mut request = fastapi_core::Request::new(fastapi_core::Method::Post, "/upload");
            let target = request.prepare_trailers();
            let (mut owner, body) = IncomingBodyOwner::chunked_with_trailers(
                Vec::new(),
                std::io::Cursor::new([b"1\r\nx\r\n0\r\nX-Trace: early\r\n".as_slice(), ending].concat()),
                &StreamingBodyConfig::new(),
                usize::MAX,
                &ParseLimits::default(),
                Some(target),
            );
            let (mut stream, _) = body.into_stream().unwrap();
            assert!(collect_chunked_test_stream(stream.as_mut()).is_err());
            assert!(request.trailers().is_none());
            assert!(!owner.finish().unwrap().complete);
        }
    }

    #[test]
    fn incoming_chunked_cancellation_preserves_partial_metadata_and_payload() {
        use std::future::{Future, poll_fn};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let wire_tail = b"bc\r\n0\r\nX-End: yes\r\n\r\n";
        let mut bytes = wire_tail.to_vec();
        bytes.extend_from_slice(b"NEXT");
        let available = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let reader = IncomingProbeReader {
            bytes,
            position: 0,
            available: Arc::clone(&available),
            drops: Arc::clone(&drops),
            fail: false,
            eof: false,
        };
        let (mut owner, body) = IncomingBodyOwner::chunked(
            b"3\r\na".to_vec(),
            reader,
            &StreamingBodyConfig::new().with_max_size(3),
            4 + wire_tail.len(),
            &ParseLimits::default(),
        );
        let (mut stream, _) = body.into_stream().unwrap();
        let mut task = Context::from_waker(Waker::noop());
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Ok(bytes))) if bytes == b"a"
        ));
        {
            let mut read = Box::pin(poll_fn(|task| stream.as_mut().poll_next(task)));
            assert!(read.as_mut().poll(&mut task).is_pending());
        }
        assert!(!owner.is_complete());
        assert!(!owner.is_fully_buffered());
        available.store(usize::MAX, Ordering::SeqCst);
        assert_eq!(collect_chunked_test_stream(stream.as_mut()).unwrap(), b"bc");
        let parts = owner.finish().unwrap();
        assert!(parts.complete);
        assert_eq!(parts.reader.position, wire_tail.len());
        assert!(parts.unread.is_empty());
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(parts);
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // Cancellation while a quoted extension and CRLF are split must retain
        // the line scanner's progress without losing or duplicating bytes.
        let remaining = b"b\"\r\nx\r\n0\r\n\r\n";
        let available = Arc::new(AtomicUsize::new(0));
        let reader = IncomingProbeReader {
            bytes: remaining.to_vec(),
            position: 0,
            available: Arc::clone(&available),
            drops: Arc::new(AtomicUsize::new(0)),
            fail: false,
            eof: false,
        };
        let (mut owner, body) = IncomingBodyOwner::chunked(
            b"1;tag=\"a".to_vec(),
            reader,
            &StreamingBodyConfig::new(),
            usize::MAX,
            &ParseLimits::default(),
        );
        let (mut stream, _) = body.into_stream().unwrap();
        {
            let mut read = Box::pin(poll_fn(|task| stream.as_mut().poll_next(task)));
            assert!(read.as_mut().poll(&mut task).is_pending());
        }
        available.store(remaining.len(), Ordering::SeqCst);
        assert_eq!(collect_chunked_test_stream(stream.as_mut()).unwrap(), b"x");
        assert!(owner.finish().unwrap().complete);
    }

    #[test]
    fn incoming_chunked_limits_exclude_pipeline_and_detect_exhausted_wire() {
        use std::io::Cursor;

        let wire = b"1\r\na\r\n1\r\nb\r\n0\r\nX-End: ok\r\n\r\n";
        let config = StreamingBodyConfig::new().with_max_size(2);
        for limit in 0..wire.len() {
            let (mut owner, body) = IncomingBodyOwner::chunked(
                Vec::new(),
                Cursor::new(wire.to_vec()),
                &config,
                limit,
                &ParseLimits::default(),
            );
            let (mut stream, _) = body.into_stream().unwrap();
            assert!(matches!(
                collect_chunked_test_stream(stream.as_mut()),
                Err(RequestBodyStreamError::TooLarge { max, .. }) if max == limit
            ));
            assert!(!owner.is_fully_buffered());
            let parts = owner.finish().unwrap();
            assert!(!parts.complete);
            assert!(parts.reader.position() as usize <= limit);
        }

        let mut input = wire.to_vec();
        input.extend(std::iter::repeat_n(b'P', 32 * 1024));
        let (mut owner, body) = IncomingBodyOwner::chunked(
            input,
            Cursor::new(Vec::<u8>::new()),
            &config,
            wire.len(),
            &ParseLimits::default(),
        );
        assert!(owner.is_fully_buffered());
        let (mut stream, _) = body.into_stream().unwrap();
        assert_eq!(collect_chunked_test_stream(stream.as_mut()).unwrap(), b"ab");
        let parts = owner.finish().unwrap();
        assert!(parts.complete);
        assert_eq!(parts.unread, vec![b'P'; 32 * 1024]);

        let incomplete = b"1\r\na\r\n0\r\n";
        let (mut owner, body) = IncomingBodyOwner::chunked(
            incomplete.to_vec(),
            Cursor::new(b"\r\nNEXT".to_vec()),
            &config,
            incomplete.len(),
            &ParseLimits::default(),
        );
        assert!(matches!(
            owner.error(),
            Some(RequestBodyStreamError::TooLarge { .. })
        ));
        let (mut stream, _) = body.into_stream().unwrap();
        assert!(matches!(
            collect_chunked_test_stream(stream.as_mut()),
            Err(RequestBodyStreamError::TooLarge { .. })
        ));
        assert_eq!(owner.finish().unwrap().reader.position(), 0);

        let (mut owner, body) = IncomingBodyOwner::chunked(
            b"3\r\nabc\r\n0\r\n\r\n".to_vec(),
            Cursor::new(Vec::<u8>::new()),
            &config,
            usize::MAX,
            &ParseLimits::default(),
        );
        assert!(!owner.is_fully_buffered());
        assert_eq!(
            owner.error(),
            Some(RequestBodyStreamError::TooLarge {
                received: 3,
                max: 2
            })
        );
        let (mut stream, _) = body.into_stream().unwrap();
        assert_eq!(
            collect_chunked_test_stream(stream.as_mut()),
            Err(RequestBodyStreamError::TooLarge {
                received: 3,
                max: 2
            })
        );
        assert!(!owner.finish().unwrap().complete);
    }

    #[test]
    fn chunked_metadata_limits_apply_to_buffered_and_incremental_inputs() {
        use std::io::Cursor;

        let cases: Vec<(&[u8], ParseLimits)> = vec![
            (
                b"1;extension=long\r\na\r\n0\r\n\r\n",
                ParseLimits {
                    max_header_line_len: 8,
                    ..ParseLimits::default()
                },
            ),
            (
                b"1;a=1\r\na\r\n1;b=2\r\nb\r\n0\r\n\r\n",
                ParseLimits {
                    max_headers_size: 5,
                    ..ParseLimits::default()
                },
            ),
            (
                b"0\r\nX:a\r\nY:b\r\n\r\n",
                ParseLimits {
                    max_headers_size: 8,
                    ..ParseLimits::default()
                },
            ),
            (
                b"0\r\nX:a\r\nY:b\r\n\r\n",
                ParseLimits {
                    max_header_count: 1,
                    ..ParseLimits::default()
                },
            ),
        ];
        for (wire, limits) in cases {
            assert!(matches!(
                parse_body_with_consumed_and_limits(
                    wire,
                    BodyLength::Chunked,
                    &BodyConfig::new(),
                    usize::MAX,
                    &limits,
                ),
                Err(BodyError::TooLarge { .. })
            ));
            for split in [0, wire.len()] {
                let mut stream = AsyncChunkedStream::with_limits(
                    wire[..split].to_vec(),
                    Cursor::new(wire[split..].to_vec()),
                    &StreamingBodyConfig::new(),
                    usize::MAX,
                    &limits,
                );
                assert!(!stream.is_fully_buffered());
                assert!(matches!(
                    collect_chunked_test_stream(Pin::new(&mut stream)),
                    Err(RequestBodyStreamError::TooLarge { .. })
                ));
            }
        }

        let limits = ParseLimits {
            max_header_line_len: 8,
            ..ParseLimits::default()
        };
        let mut stream = AsyncChunkedStream::with_limits(
            Vec::new(),
            Cursor::new(b"1;never-ending-extension".to_vec()),
            &StreamingBodyConfig::new(),
            usize::MAX,
            &limits,
        );
        assert!(matches!(
            collect_chunked_test_stream(Pin::new(&mut stream)),
            Err(RequestBodyStreamError::TooLarge { max: 8, .. })
        ));
        assert!(stream.buffer.len() <= 9);
        assert_eq!(stream.into_parts().0.position(), 9);
    }

    #[test]
    fn incoming_chunked_error_is_visible_before_output_and_emitted_once() {
        use std::io::Cursor;

        let (mut owner, body) = IncomingBodyOwner::chunked(
            b"1\r\na\r\n0\r\nContent-Length: 1\r\n\r\n".to_vec(),
            Cursor::new(Vec::<u8>::new()),
            &StreamingBodyConfig::new(),
            usize::MAX,
            &ParseLimits::default(),
        );
        assert!(matches!(
            owner.error(),
            Some(RequestBodyStreamError::InvalidFraming(_))
        ));
        assert!(!owner.is_fully_buffered());
        let mut task = Context::from_waker(Waker::noop());
        assert!(owner.poll_finished(&mut task).is_ready());
        let (mut stream, _) = body.into_stream().unwrap();
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(Some(Err(RequestBodyStreamError::InvalidFraming(_))))
        ));
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(None)
        ));
        let parts = owner.finish().unwrap();
        assert!(!parts.complete);
        assert!(matches!(
            parts.error,
            Some(RequestBodyStreamError::InvalidFraming(_))
        ));
        assert_eq!(parts.reader.position(), 0);
    }

    #[test]
    fn incoming_chunked_keeps_reader_on_eof_error_and_revocation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::Wake;

        struct WakeCount(AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        for fail in [false, true] {
            let drops = Arc::new(AtomicUsize::new(0));
            let reader = IncomingProbeReader {
                bytes: Vec::new(),
                position: 0,
                available: Arc::new(AtomicUsize::new(0)),
                drops: Arc::clone(&drops),
                fail,
                eof: true,
            };
            let (mut owner, body) = IncomingBodyOwner::chunked(
                b"1\r\n".to_vec(),
                reader,
                &StreamingBodyConfig::new(),
                usize::MAX,
                &ParseLimits::default(),
            );
            let (mut stream, _) = body.into_stream().unwrap();
            let error = collect_chunked_test_stream(stream.as_mut()).unwrap_err();
            if fail {
                assert!(matches!(&error, RequestBodyStreamError::Io(_)));
            } else {
                assert_eq!(error, RequestBodyStreamError::ConnectionClosed);
            }
            assert_eq!(owner.error(), Some(error));
            assert!(!owner.is_fully_buffered());
            assert_eq!(drops.load(Ordering::SeqCst), 0);
            let parts = owner.finish().unwrap();
            assert!(!parts.complete);
            drop(parts);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }

        for recover in [false, true] {
            let drops = Arc::new(AtomicUsize::new(0));
            let reader = IncomingProbeReader {
                bytes: Vec::new(),
                position: 0,
                available: Arc::new(AtomicUsize::new(0)),
                drops: Arc::clone(&drops),
                fail: false,
                eof: false,
            };
            let (mut owner, body) = IncomingBodyOwner::chunked(
                Vec::new(),
                reader,
                &StreamingBodyConfig::new(),
                usize::MAX,
                &ParseLimits::default(),
            );
            let (mut escaped, _) = body.into_stream().unwrap();
            let wakes = Arc::new(WakeCount(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&wakes));
            let mut task = Context::from_waker(&waker);
            assert!(escaped.as_mut().poll_next(&mut task).is_pending());
            if recover {
                let parts = owner.finish().unwrap();
                assert!(!parts.complete);
                drop(parts);
            } else {
                drop(owner);
            }
            assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            assert!(matches!(
                escaped.as_mut().poll_next(&mut task),
                Poll::Ready(Some(Err(RequestBodyStreamError::ConnectionClosed)))
            ));
            assert!(matches!(
                escaped.as_mut().poll_next(&mut task),
                Poll::Ready(None)
            ));
        }
    }

    #[test]
    fn chunked_large_announced_chunks_and_zero_chunk_config_stay_bounded() {
        use std::io::Cursor;
        use std::sync::atomic::AtomicUsize;

        let size = 16 * 1024 * 1024 + 1;
        let initial = format!("{size:x}\r\nhead").into_bytes();
        let reader = IncomingProbeReader {
            bytes: Vec::new(),
            position: 0,
            available: Arc::new(AtomicUsize::new(0)),
            drops: Arc::new(AtomicUsize::new(0)),
            fail: false,
            eof: false,
        };
        let mut stream = AsyncChunkedStream::new(
            initial,
            reader,
            &StreamingBodyConfig::new()
                .with_max_size(size)
                .with_chunk_size(4),
        );
        let mut task = Context::from_waker(Waker::noop());
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut task),
            Poll::Ready(Some(Ok(bytes))) if bytes == b"head"
        ));
        assert_eq!(stream.bytes_decoded(), 4);
        assert_eq!(stream.read_buffer.len(), 4);
        assert!(Pin::new(&mut stream).poll_next(&mut task).is_pending());

        let mut config = StreamingBodyConfig::new().with_max_size(3);
        config.chunk_size = 0;
        let mut stream = AsyncChunkedStream::new(
            Vec::new(),
            Cursor::new(b"3\r\nabc\r\n0\r\n\r\n".to_vec()),
            &config,
        );
        for byte in b"abc" {
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut task),
                Poll::Ready(Some(Ok(bytes))) if bytes == [*byte]
            ));
        }
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut task),
            Poll::Ready(None)
        ));
        assert!(stream.is_complete());
    }

    #[test]
    fn incoming_chunked_metadata_yields_and_wakes_after_unlocking() {
        use std::io::Cursor;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::Wake;

        struct LockCheckingWake {
            state: Arc<Mutex<IncomingBodyState<Cursor<Vec<u8>>>>>,
            count: AtomicUsize,
        }

        impl Wake for LockCheckingWake {
            fn wake(self: Arc<Self>) {
                assert!(
                    self.state.try_lock().is_ok(),
                    "wake called with body mutex held"
                );
                self.count.fetch_add(1, Ordering::SeqCst);
            }
        }

        let wire = format!("0;long=\"{}\"\r\n\r\n", "a".repeat(200)).into_bytes();
        let (mut owner, body) = IncomingBodyOwner::chunked(
            Vec::new(),
            Cursor::new(wire.clone()),
            &StreamingBodyConfig::new(),
            wire.len(),
            &ParseLimits::default(),
        );
        let (mut stream, _) = body.into_stream().unwrap();
        let wakes = Arc::new(LockCheckingWake {
            state: Arc::clone(&owner.state),
            count: AtomicUsize::new(0),
        });
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);
        assert!(stream.as_mut().poll_next(&mut task).is_pending());
        assert_eq!(wakes.count.load(Ordering::SeqCst), 1);
        assert!(!owner.is_complete());
        for _ in 0..10 {
            if matches!(stream.as_mut().poll_next(&mut task), Poll::Ready(None)) {
                break;
            }
        }
        assert!(owner.is_complete());
        assert!(owner.is_fully_buffered());
        assert!(owner.finish().unwrap().complete);
    }

    #[test]
    fn incoming_chunked_marks_arrival_when_final_framing_read_yields() {
        use std::io::Cursor;

        // The final LF arrives in the poll's last permitted framing/read step.
        // The stream yields before consuming it, but the arrival timer must stop.
        let wire = format!("0;pad=\"{}\"\r\n\r\n", "a".repeat(51)).into_bytes();
        assert_eq!(wire.len(), 63);
        let (mut owner, body) = IncomingBodyOwner::chunked(
            Vec::new(),
            Cursor::new(wire.clone()),
            &StreamingBodyConfig::new(),
            wire.len(),
            &ParseLimits::default(),
        );
        let (mut stream, _) = body.into_stream().unwrap();
        let mut task = Context::from_waker(Waker::noop());
        assert!(stream.as_mut().poll_next(&mut task).is_pending());
        assert!(owner.is_fully_buffered());
        assert!(!owner.is_complete());
        assert!(matches!(
            stream.as_mut().poll_next(&mut task),
            Poll::Ready(None)
        ));
        assert!(owner.finish().unwrap().complete);
    }
}
