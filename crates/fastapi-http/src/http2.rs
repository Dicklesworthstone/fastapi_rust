//! HTTP/2 (RFC 7540) framing + HPACK (RFC 7541).
//!
//! Scope (bd-2c9t):
//! - Implement enough of HTTP/2 to accept cleartext prior-knowledge connections (h2c)
//! - Provide a correct HPACK decoder (including Huffman) for request headers
//!
//! This module intentionally avoids Tokio/Hyper and uses only asupersync for async I/O.

use asupersync::io::{AsyncRead, AsyncWrite, ReadBuf};
use asupersync::net::TcpStream;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};

/// HTTP/2 connection preface for prior-knowledge cleartext.
pub const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// HTTP/2 frame type (RFC 7540).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Data = 0x0,
    Headers = 0x1,
    Priority = 0x2,
    RstStream = 0x3,
    Settings = 0x4,
    PushPromise = 0x5,
    Ping = 0x6,
    Goaway = 0x7,
    WindowUpdate = 0x8,
    Continuation = 0x9,
    Unknown = 0xFF,
}

impl FrameType {
    #[must_use]
    pub fn from_u8(v: u8) -> Self {
        match v {
            0x0 => Self::Data,
            0x1 => Self::Headers,
            0x2 => Self::Priority,
            0x3 => Self::RstStream,
            0x4 => Self::Settings,
            0x5 => Self::PushPromise,
            0x6 => Self::Ping,
            0x7 => Self::Goaway,
            0x8 => Self::WindowUpdate,
            0x9 => Self::Continuation,
            _ => Self::Unknown,
        }
    }
}

/// A parsed HTTP/2 frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub length: u32, // 24-bit
    pub frame_type: u8,
    pub flags: u8,
    pub stream_id: u32, // 31-bit
}

impl FrameHeader {
    pub const LEN: usize = 9;

    #[must_use]
    pub fn frame_type(&self) -> FrameType {
        FrameType::from_u8(self.frame_type)
    }

    #[must_use]
    pub fn is_stream_zero(&self) -> bool {
        self.stream_id == 0
    }
}

/// A full HTTP/2 frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
pub enum Http2Error {
    Io(io::Error),
    Protocol(&'static str),
    Hpack(HpackError),
}

impl std::fmt::Display for Http2Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "http2 I/O error: {e}"),
            Self::Protocol(m) => write!(f, "http2 protocol error: {m}"),
            Self::Hpack(e) => write!(f, "hpack error: {e}"),
        }
    }
}

impl std::error::Error for Http2Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Hpack(e) => Some(e),
            Self::Protocol(_) => None,
        }
    }
}

impl From<io::Error> for Http2Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<HpackError> for Http2Error {
    fn from(e: HpackError) -> Self {
        Self::Hpack(e)
    }
}

/// A simple framed HTTP/2 I/O wrapper.
#[derive(Debug)]
pub struct FramedH2 {
    stream: TcpStream,
    rx: Vec<u8>,
    read_buffer: Box<[u8]>,
    tx: Vec<u8>,
    tx_offset: usize,
}

impl FramedH2 {
    #[must_use]
    pub fn new(stream: TcpStream, buffered: Vec<u8>) -> Self {
        Self {
            stream,
            rx: buffered,
            read_buffer: vec![0; 8192].into_boxed_slice(),
            tx: Vec::new(),
            tx_offset: 0,
        }
    }

    /// Whether the parser retains any bytes of the next frame.
    pub(crate) fn has_buffered_read(&self) -> bool {
        !self.rx.is_empty()
    }

    /// Whether a queued frame still needs to be written or flushed.
    pub(crate) fn has_pending_write(&self) -> bool {
        !self.tx.is_empty()
    }

    pub(crate) fn pending_write_len(&self) -> usize {
        self.tx.len()
    }

    /// Bytes not yet written to the socket. Only actual offset progress
    /// renews the connection owner's response output deadline.
    pub(crate) fn pending_write_remaining(&self) -> usize {
        self.tx.len().saturating_sub(self.tx_offset)
    }

    /// Discard a frame only before its first byte reaches the transport.
    /// A partially written frame must finish or close the whole connection.
    pub(crate) fn discard_unwritten_frame(&mut self) -> bool {
        if self.tx_offset != 0 || self.tx.is_empty() {
            return false;
        }
        self.tx.clear();
        true
    }

    /// Wait for the first buffered byte without consuming a frame.
    ///
    /// The server uses this to distinguish idle connection time from the
    /// absolute deadline for receiving a request's frames.
    pub(crate) async fn wait_for_data(&mut self) -> Result<(), Http2Error> {
        if !self.has_buffered_read() {
            self.read_more().await?;
        }
        Ok(())
    }

    /// Read the next HTTP/2 frame. Dropping a pending read leaves every byte
    /// buffered for the next poll, including a fully received frame header.
    pub async fn read_frame(&mut self, max_frame_size: u32) -> Result<Frame, Http2Error> {
        poll_fn(|task| self.poll_read_frame(task, max_frame_size)).await
    }

    /// Poll one frame without consuming a partial header or payload.
    pub(crate) fn poll_read_frame(
        &mut self,
        task: &mut Context<'_>,
        max_frame_size: u32,
    ) -> Poll<Result<Frame, Http2Error>> {
        poll_read_frame_bytes(
            &mut self.stream,
            &mut self.rx,
            &mut self.read_buffer,
            task,
            max_frame_size,
        )
    }

    /// Write an HTTP/2 frame.
    ///
    /// If this future is cancelled after queuing the frame, its remaining bytes
    /// stay queued. The connection owner must finish that frame before starting
    /// another write.
    pub async fn write_frame(
        &mut self,
        frame_type: FrameType,
        flags: u8,
        stream_id: u32,
        payload: &[u8],
    ) -> Result<(), Http2Error> {
        self.queue_frame(frame_type, flags, stream_id, payload)?;
        poll_fn(|task| self.poll_flush_frame(task)).await
    }

    /// Queue one frame. The connection owner must finish it before queuing
    /// another write unit, so a stalled socket cannot accumulate response data.
    pub(crate) fn queue_frame(
        &mut self,
        frame_type: FrameType,
        flags: u8,
        stream_id: u32,
        payload: &[u8],
    ) -> Result<(), Http2Error> {
        if self.has_pending_write() {
            return Err(Http2Error::Protocol(
                "previous HTTP/2 frame is still pending",
            ));
        }
        append_frame(&mut self.tx, frame_type, flags, stream_id, payload)?;
        self.tx_offset = 0;
        Ok(())
    }

    /// Retain a complete field section as one indivisible write unit. HTTP/2
    /// forbids inserting a control frame between HEADERS and CONTINUATION,
    /// including when a reset arrives during a partially completed write.
    pub(crate) fn queue_header_block(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        block: &[u8],
    ) -> Result<(), Http2Error> {
        if self.has_pending_write() {
            return Err(Http2Error::Protocol(
                "previous HTTP/2 frame is still pending",
            ));
        }
        append_header_block(&mut self.tx, stream_id, end_stream, block)?;
        self.tx_offset = 0;
        Ok(())
    }

    /// Flush pending output, or receive one frame while its socket write is
    /// blocked. Completion wins so an already-sent END_STREAM cannot cause a
    /// legitimate next request to be misclassified as an overlapping stream.
    pub(crate) fn poll_flush_or_read(
        &mut self,
        task: &mut Context<'_>,
        max_frame_size: u32,
    ) -> Poll<Result<Option<Frame>, Http2Error>> {
        poll_flush_or_read_bytes(
            &mut self.stream,
            &mut self.rx,
            &mut self.read_buffer,
            &mut self.tx,
            &mut self.tx_offset,
            task,
            max_frame_size,
        )
    }

    /// Advance the current frame, preserving the write offset across polls and
    /// caller cancellation. Success means the complete frame has been flushed.
    pub(crate) fn poll_flush_frame(
        &mut self,
        task: &mut Context<'_>,
    ) -> Poll<Result<(), Http2Error>> {
        poll_flush_frame_bytes(&mut self.stream, &mut self.tx, &mut self.tx_offset, task)
    }

    async fn read_more(&mut self) -> io::Result<()> {
        let read = read_once(&mut self.stream, &mut self.read_buffer).await?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF"));
        }
        self.rx.extend_from_slice(&self.read_buffer[..read]);
        Ok(())
    }
}

fn append_frame(
    out: &mut Vec<u8>,
    frame_type: FrameType,
    flags: u8,
    stream_id: u32,
    payload: &[u8],
) -> Result<(), Http2Error> {
    if stream_id & 0x8000_0000 != 0 {
        return Err(Http2Error::Protocol("reserved bit set in stream_id"));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| Http2Error::Protocol("payload length too large"))?;
    if len > 0x00FF_FFFF {
        return Err(Http2Error::Protocol("payload length exceeds 24-bit limit"));
    }
    out.reserve(FrameHeader::LEN + payload.len());
    out.extend_from_slice(&[
        ((len >> 16) & 0xff) as u8,
        ((len >> 8) & 0xff) as u8,
        (len & 0xff) as u8,
        frame_type as u8,
        flags,
    ]);
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

fn append_header_block(
    out: &mut Vec<u8>,
    stream_id: u32,
    end_stream: bool,
    block: &[u8],
) -> Result<(), Http2Error> {
    // Every legal peer setting accepts 16 KiB frames. A SETTINGS change cannot
    // invalidate the unsent tail of an already-queued field section.
    const FRAGMENT_SIZE: usize = 16 * 1024;
    let mut remaining = block;
    let mut first = true;
    loop {
        let (fragment, rest) = remaining.split_at(remaining.len().min(FRAGMENT_SIZE));
        let flags = u8::from(first && end_stream) | if rest.is_empty() { 0x4 } else { 0 };
        append_frame(
            out,
            if first {
                FrameType::Headers
            } else {
                FrameType::Continuation
            },
            flags,
            stream_id,
            fragment,
        )?;
        if rest.is_empty() {
            return Ok(());
        }
        first = false;
        remaining = rest;
    }
}

fn poll_flush_or_read_bytes<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    rx: &mut Vec<u8>,
    read_buffer: &mut [u8],
    tx: &mut Vec<u8>,
    offset: &mut usize,
    task: &mut Context<'_>,
    max_frame_size: u32,
) -> Poll<Result<Option<Frame>, Http2Error>> {
    if let Poll::Ready(result) = poll_flush_frame_bytes(stream, tx, offset, task) {
        return Poll::Ready(result.map(|()| None));
    }
    poll_read_frame_bytes(stream, rx, read_buffer, task, max_frame_size)
        .map(|result| result.map(Some))
}

fn poll_read_frame_bytes<R: AsyncRead + Unpin>(
    stream: &mut R,
    rx: &mut Vec<u8>,
    read_buffer: &mut [u8],
    task: &mut Context<'_>,
    max_frame_size: u32,
) -> Poll<Result<Frame, Http2Error>> {
    loop {
        if rx.len() >= FrameHeader::LEN {
            let length = (u32::from(rx[0]) << 16) | (u32::from(rx[1]) << 8) | u32::from(rx[2]);
            if length > max_frame_size {
                return Poll::Ready(Err(Http2Error::Protocol(
                    "frame length exceeds max_frame_size",
                )));
            }
            let frame_len = FrameHeader::LEN + length as usize;
            if rx.len() >= frame_len {
                let header = FrameHeader {
                    length,
                    frame_type: rx[3],
                    flags: rx[4],
                    stream_id: u32::from_be_bytes([rx[5], rx[6], rx[7], rx[8]]) & 0x7FFF_FFFF,
                };
                let payload = rx.drain(..frame_len).skip(FrameHeader::LEN).collect();
                return Poll::Ready(Ok(Frame { header, payload }));
            }
        }

        // Reuse the connection's scratch buffer rather than allocating per read.
        let mut read_buf = ReadBuf::new(read_buffer);
        match Pin::new(&mut *stream).poll_read(task, &mut read_buf) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error.into())),
            Poll::Ready(Ok(())) => {
                if read_buf.filled().is_empty() {
                    return Poll::Ready(Err(
                        io::Error::new(io::ErrorKind::UnexpectedEof, "EOF").into()
                    ));
                }
                rx.extend_from_slice(read_buf.filled());
            }
        }
    }
}

fn poll_flush_frame_bytes<W: AsyncWrite + Unpin>(
    stream: &mut W,
    tx: &mut Vec<u8>,
    offset: &mut usize,
    task: &mut Context<'_>,
) -> Poll<Result<(), Http2Error>> {
    if tx.is_empty() {
        return Poll::Ready(Ok(()));
    }
    while *offset < tx.len() {
        match Pin::new(&mut *stream).poll_write(task, &tx[*offset..]) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error.into())),
            Poll::Ready(Ok(0)) => {
                return Poll::Ready(Err(
                    io::Error::new(io::ErrorKind::WriteZero, "write zero").into()
                ));
            }
            Poll::Ready(Ok(written)) => *offset += written,
        }
    }
    match Pin::new(stream).poll_flush(task) {
        Poll::Pending => Poll::Pending,
        Poll::Ready(Err(error)) => Poll::Ready(Err(error.into())),
        Poll::Ready(Ok(())) => {
            tx.clear();
            *offset = 0;
            Poll::Ready(Ok(()))
        }
    }
}

async fn read_once(stream: &mut TcpStream, buffer: &mut [u8]) -> io::Result<usize> {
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

// =============================================================================
// HPACK decoder (RFC 7541)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HpackError {
    InvalidInteger,
    InvalidString,
    InvalidIndex,
    InvalidHuffman,
    DynamicTableSizeUpdateOutOfRange,
    DynamicTableSizeUpdateAfterHeader,
    HeaderListTooLarge,
}

impl std::fmt::Display for HpackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for HpackError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HeaderField {
    name: Vec<u8>,
    value: Vec<u8>,
    size: usize,
}

impl HeaderField {
    fn new(name: Vec<u8>, value: Vec<u8>) -> Self {
        let size = 32 + name.len() + value.len();
        Self { name, value, size }
    }
}

/// HPACK decoder with a dynamic table.
#[derive(Debug)]
pub struct HpackDecoder {
    dynamic: VecDeque<HeaderField>,
    dynamic_size: usize,
    dynamic_max_size: usize,
    dynamic_size_limit: usize,
    max_header_list_size: usize,
}

/// Decoded HPACK headers (name, value) as raw bytes.
pub type HeaderList = Vec<(Vec<u8>, Vec<u8>)>;

impl Default for HpackDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl HpackDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            dynamic: VecDeque::new(),
            dynamic_size: 0,
            dynamic_max_size: 4096,
            dynamic_size_limit: 4096,
            max_header_list_size: 64 * 1024,
        }
    }

    /// Set the locally permitted dynamic table size.
    ///
    /// A peer's in-band size updates may shrink and regrow its table up to this
    /// ceiling. Settings received from that peer constrain our response encoder,
    /// not this request decoder.
    pub fn set_dynamic_table_max_size(&mut self, n: usize) {
        self.dynamic_size_limit = n;
        self.dynamic_max_size = n;
        self.evict_to_max();
    }

    pub fn set_max_header_list_size(&mut self, n: usize) {
        self.max_header_list_size = n;
    }

    pub fn decode(&mut self, block: &[u8]) -> Result<HeaderList, HpackError> {
        let mut out: HeaderList = Vec::new();
        let mut remaining = self.max_header_list_size;
        let mut i = 0usize;

        while i < block.len() {
            let b = block[i];

            if (b & 0x80) != 0 {
                // Indexed Header Field Representation (1xxxxxxx).
                // Check the budget before copying even an indexed value.
                let (index, used) = decode_integer(&block[i..], 7)?;
                i += used;
                let (name, value) = self.get_indexed(index)?;
                remaining = remaining
                    .checked_sub(32)
                    .and_then(|n| n.checked_sub(name.len()))
                    .and_then(|n| n.checked_sub(value.len()))
                    .ok_or(HpackError::HeaderListTooLarge)?;
                out.push((name.to_vec(), value.to_vec()));
                continue;
            }

            if (b & 0xC0) == 0x40 {
                // Literal Header Field with Incremental Indexing (01xxxxxx).
                let budget = remaining
                    .checked_sub(32)
                    .ok_or(HpackError::HeaderListTooLarge)?;
                let (name, value, used) = self.decode_literal(&block[i..], 6, budget)?;
                i += used;
                remaining = budget - name.len() - value.len();
                self.insert_dynamic(name.clone(), value.clone());
                out.push((name, value));
                continue;
            }

            if (b & 0xE0) == 0x20 {
                // Dynamic Table Size Update (001xxxxx).
                if !out.is_empty() {
                    return Err(HpackError::DynamicTableSizeUpdateAfterHeader);
                }
                let (new_size, used) = decode_integer(&block[i..], 5)?;
                i += used;
                if new_size > self.dynamic_size_limit {
                    return Err(HpackError::DynamicTableSizeUpdateOutOfRange);
                }
                self.dynamic_max_size = new_size;
                self.evict_to_max();
                continue;
            }

            // Literal Header Field without Indexing / Never Indexed.
            // 0000xxxx and 0001xxxx share the same literal payload shape.
            let budget = remaining
                .checked_sub(32)
                .ok_or(HpackError::HeaderListTooLarge)?;
            let (name, value, used) = self.decode_literal(&block[i..], 4, budget)?;
            i += used;
            remaining = budget - name.len() - value.len();
            out.push((name, value));
        }

        Ok(out)
    }

    fn decode_literal(
        &self,
        buf: &[u8],
        name_prefix_bits: u8,
        budget: usize,
    ) -> Result<(Vec<u8>, Vec<u8>, usize), HpackError> {
        // Name: either indexed (prefix integer) or literal string (0 + string).
        let first = buf[0];
        let name_index_prefix_mask = (1u8 << name_prefix_bits) - 1;
        let name_index = usize::from(first & name_index_prefix_mask);

        let mut used = 0usize;
        let name = if name_index == 0 {
            used += 1;
            let (name_bytes, n_used) = decode_string(&buf[used..], budget)?;
            used += n_used;
            name_bytes
        } else {
            let (index, n_used) = decode_integer(buf, name_prefix_bits)?;
            used += n_used;
            let (name, _value) = self.get_indexed(index)?;
            if name.len() > budget {
                return Err(HpackError::HeaderListTooLarge);
            }
            name.to_vec()
        };

        let (value, v_used) = decode_string(&buf[used..], budget - name.len())?;
        used += v_used;
        Ok((name, value, used))
    }

    fn get_indexed(&self, index: usize) -> Result<(&[u8], &[u8]), HpackError> {
        if index == 0 {
            return Err(HpackError::InvalidIndex);
        }
        let static_len = STATIC_TABLE.len();
        if index <= static_len {
            return Ok(STATIC_TABLE[index - 1]);
        }
        let dyn_index = index - static_len - 1;
        let field = self
            .dynamic
            .get(dyn_index)
            .ok_or(HpackError::InvalidIndex)?;
        Ok((&field.name, &field.value))
    }

    fn insert_dynamic(&mut self, name: Vec<u8>, value: Vec<u8>) {
        let field = HeaderField::new(name, value);
        if field.size > self.dynamic_max_size {
            self.dynamic.clear();
            self.dynamic_size = 0;
            return;
        }
        self.dynamic.push_front(field);
        self.dynamic_size = self.dynamic.iter().map(|f| f.size).sum();
        self.evict_to_max();
    }

    fn evict_to_max(&mut self) {
        while self.dynamic_size > self.dynamic_max_size {
            let Some(back) = self.dynamic.pop_back() else {
                self.dynamic_size = 0;
                break;
            };
            self.dynamic_size = self.dynamic_size.saturating_sub(back.size);
        }
    }
}

fn decode_integer(buf: &[u8], prefix_bits: u8) -> Result<(usize, usize), HpackError> {
    if buf.is_empty() || prefix_bits == 0 || prefix_bits > 8 {
        return Err(HpackError::InvalidInteger);
    }
    let prefix_max = (1usize << prefix_bits) - 1;
    let mut value = usize::from(buf[0] & (prefix_max as u8));
    if value < prefix_max {
        return Ok((value, 1));
    }
    let mut m = 0u32;
    let mut idx = 1usize;
    loop {
        let b = *buf.get(idx).ok_or(HpackError::InvalidInteger)?;
        idx += 1;
        let chunk = usize::from(b & 0x7f);
        if m >= usize::BITS || chunk > (usize::MAX >> m) {
            return Err(HpackError::InvalidInteger);
        }
        value = value
            .checked_add(chunk << m)
            .ok_or(HpackError::InvalidInteger)?;
        if (b & 0x80) == 0 {
            break;
        }
        m += 7;
    }
    Ok((value, idx))
}

fn decode_string(buf: &[u8], max_decoded: usize) -> Result<(Vec<u8>, usize), HpackError> {
    if buf.is_empty() {
        return Err(HpackError::InvalidString);
    }
    let huffman = (buf[0] & 0x80) != 0;
    let (len, used) = decode_integer(buf, 7)?;
    let start = used;
    let end = start.checked_add(len).ok_or(HpackError::InvalidString)?;
    let s = buf.get(start..end).ok_or(HpackError::InvalidString)?;
    if huffman {
        let decoded = huffman_decode(s, max_decoded)?;
        Ok((decoded, end))
    } else {
        if s.len() > max_decoded {
            return Err(HpackError::HeaderListTooLarge);
        }
        Ok((s.to_vec(), end))
    }
}

// =============================================================================
// HPACK encoder (minimal, for HTTP/2 responses)
// =============================================================================

fn encode_integer(out: &mut Vec<u8>, first: u8, prefix_bits: u8, mut value: usize) {
    let prefix_max = (1usize << prefix_bits) - 1;
    if value < prefix_max {
        out.push(first | (value as u8));
        return;
    }

    out.push(first | (prefix_max as u8));
    value -= prefix_max;
    while value >= 128 {
        out.push(((value & 0x7f) as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn encode_string(out: &mut Vec<u8>, bytes: &[u8]) {
    // Huffman bit = 0 (no huffman); length uses a 7-bit prefixed integer.
    encode_integer(out, 0x00, 7, bytes.len());
    out.extend_from_slice(bytes);
}

/// Encode a literal header field without indexing (RFC 7541).
///
/// This is intentionally minimal:
/// - never uses huffman
/// - never indexes into dynamic table
/// - always encodes the name as a literal (name-index = 0)
pub fn hpack_encode_literal_without_indexing(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    // Literal Header Field without Indexing:
    // 0000xxxx where xxxx is the name index (4-bit prefix integer).
    // We always use name-index = 0 (literal name follows).
    encode_integer(out, 0x00, 4, 0);
    encode_string(out, name);
    encode_string(out, value);
}

// Static table: RFC 7541 Appendix A.
// Kept as bytes to avoid UTF-8 assumptions (header fields are bytes in HTTP/2).
const STATIC_TABLE: [(&[u8], &[u8]); 61] = [
    (b":authority", b""),
    (b":method", b"GET"),
    (b":method", b"POST"),
    (b":path", b"/"),
    (b":path", b"/index.html"),
    (b":scheme", b"http"),
    (b":scheme", b"https"),
    (b":status", b"200"),
    (b":status", b"204"),
    (b":status", b"206"),
    (b":status", b"304"),
    (b":status", b"400"),
    (b":status", b"404"),
    (b":status", b"500"),
    (b"accept-charset", b""),
    (b"accept-encoding", b"gzip, deflate"),
    (b"accept-language", b""),
    (b"accept-ranges", b""),
    (b"accept", b""),
    (b"access-control-allow-origin", b""),
    (b"age", b""),
    (b"allow", b""),
    (b"authorization", b""),
    (b"cache-control", b""),
    (b"content-disposition", b""),
    (b"content-encoding", b""),
    (b"content-language", b""),
    (b"content-length", b""),
    (b"content-location", b""),
    (b"content-range", b""),
    (b"content-type", b""),
    (b"cookie", b""),
    (b"date", b""),
    (b"etag", b""),
    (b"expect", b""),
    (b"expires", b""),
    (b"from", b""),
    (b"host", b""),
    (b"if-match", b""),
    (b"if-modified-since", b""),
    (b"if-none-match", b""),
    (b"if-range", b""),
    (b"if-unmodified-since", b""),
    (b"last-modified", b""),
    (b"link", b""),
    (b"location", b""),
    (b"max-forwards", b""),
    (b"proxy-authenticate", b""),
    (b"proxy-authorization", b""),
    (b"range", b""),
    (b"referer", b""),
    (b"refresh", b""),
    (b"retry-after", b""),
    (b"server", b""),
    (b"set-cookie", b""),
    (b"strict-transport-security", b""),
    (b"transfer-encoding", b""),
    (b"user-agent", b""),
    (b"vary", b""),
    (b"via", b""),
    (b"www-authenticate", b""),
];

#[derive(Debug, Clone, Copy)]
struct HuffmanNode {
    left: Option<usize>,
    right: Option<usize>,
    sym: Option<u16>,
}

fn huffman_tree() -> &'static Vec<HuffmanNode> {
    static TREE: OnceLock<Vec<HuffmanNode>> = OnceLock::new();
    TREE.get_or_init(|| {
        let mut nodes = vec![HuffmanNode {
            left: None,
            right: None,
            sym: None,
        }];

        for (sym, (&code, &bits)) in HUFFMAN_CODES.iter().zip(HUFFMAN_BITS.iter()).enumerate() {
            let mut cur = 0usize;
            for bit_index in (0..bits).rev() {
                let bit = (code >> bit_index) & 1;
                let next_idx = if bit == 0 {
                    nodes[cur].left
                } else {
                    nodes[cur].right
                };

                cur = if let Some(idx) = next_idx {
                    idx
                } else {
                    let idx = nodes.len();
                    nodes.push(HuffmanNode {
                        left: None,
                        right: None,
                        sym: None,
                    });
                    if bit == 0 {
                        nodes[cur].left = Some(idx);
                    } else {
                        nodes[cur].right = Some(idx);
                    }
                    idx
                };
            }
            nodes[cur].sym = Some(u16::try_from(sym).unwrap_or(256));
        }

        nodes
    })
}

fn eos_prefix_nodes() -> &'static Vec<bool> {
    static NODES: OnceLock<Vec<bool>> = OnceLock::new();
    NODES.get_or_init(|| {
        let tree = huffman_tree();
        let mut is_prefix = vec![false; tree.len()];
        let eos_code = HUFFMAN_CODES[256];
        let eos_bits = HUFFMAN_BITS[256];

        let mut cur = 0usize;
        is_prefix[cur] = true;
        for bit_index in (0..eos_bits).rev() {
            let bit = (eos_code >> bit_index) & 1;
            cur = if bit == 0 {
                tree[cur].left.expect("eos left")
            } else {
                tree[cur].right.expect("eos right")
            };
            if cur >= is_prefix.len() {
                break;
            }
            is_prefix[cur] = true;
        }
        is_prefix
    })
}

fn huffman_decode(bytes: &[u8], max_decoded: usize) -> Result<Vec<u8>, HpackError> {
    let tree = huffman_tree();
    let eos_prefix = eos_prefix_nodes();

    let mut out = Vec::with_capacity(bytes.len().min(max_decoded));
    let mut cur = 0usize;
    let mut trailing_bits = 0u8;

    for &byte in bytes {
        for bit_shift in (0..8).rev() {
            let bit = (byte >> bit_shift) & 1;
            cur = if bit == 0 {
                tree[cur].left.ok_or(HpackError::InvalidHuffman)?
            } else {
                tree[cur].right.ok_or(HpackError::InvalidHuffman)?
            };
            trailing_bits += 1;
            if let Some(sym) = tree[cur].sym {
                if sym == 256 {
                    // EOS must not appear in the decoded stream.
                    return Err(HpackError::InvalidHuffman);
                }
                if out.len() == max_decoded {
                    return Err(HpackError::HeaderListTooLarge);
                }
                out.push(u8::try_from(sym).map_err(|_| HpackError::InvalidHuffman)?);
                cur = 0;
                trailing_bits = 0;
            }
        }
    }

    // Padding must be at most seven bits and match the prefix of EOS.
    if trailing_bits > 7 || (cur != 0 && !eos_prefix.get(cur).copied().unwrap_or(false)) {
        return Err(HpackError::InvalidHuffman);
    }

    Ok(out)
}

// Huffman table: RFC 7541 Appendix B.
// code (MSB-first) + bit-length for symbols 0..=256 (EOS).
//
// This is large but stable; keep it as constants so the decoder stays dependency-free.
#[rustfmt::skip]
#[allow(clippy::unreadable_literal)]
const HUFFMAN_CODES: [u32; 257] = [
    0x1ff8,0x7fffd8,0xfffffe2,0xfffffe3,0xfffffe4,0xfffffe5,0xfffffe6,0xfffffe7,
    0xfffffe8,0xffffea,0x3ffffffc,0xfffffe9,0xfffffea,0x3ffffffd,0xfffffeb,0xfffffec,
    0xfffffed,0xfffffee,0xfffffef,0xffffff0,0xffffff1,0xffffff2,0x3ffffffe,0xffffff3,
    0xffffff4,0xffffff5,0xffffff6,0xffffff7,0xffffff8,0xffffff9,0xffffffa,0xffffffb,
    0x14,0x3f8,0x3f9,0xffa,0x1ff9,0x15,0xf8,0x7fa,0x3fa,0x3fb,0xf9,0x7fb,0xfa,
    0x16,0x17,0x18,0x0,0x1,0x2,0x19,0x1a,0x1b,0x1c,0x1d,0x1e,0x1f,0x5c,0xfb,
    0x7ffc,0x20,0xffb,0x3fc,0x1ffa,0x21,0x5d,0x5e,0x5f,0x60,0x61,0x62,0x63,
    0x64,0x65,0x66,0x67,0x68,0x69,0x6a,0x6b,0x6c,0x6d,0x6e,0x6f,0x70,0x71,
    0x72,0xfc,0x73,0xfd,0x1ffb,0x7fff0,0x1ffc,0x3ffc,0x22,0x7ffd,0x3,0x23,0x4,
    0x24,0x5,0x25,0x26,0x27,0x6,0x74,0x75,0x28,0x29,0x2a,0x7,0x2b,0x76,0x2c,
    0x8,0x9,0x2d,0x77,0x78,0x79,0x7a,0x7b,0x7ffe,0x7fc,0x3ffd,0x1ffd,0xffffffc,
    0xfffe6,0x3fffd2,0xfffe7,0xfffe8,0x3fffd3,0x3fffd4,0x3fffd5,0x7fffd9,0x3fffd6,
    0x7fffda,0x7fffdb,0x7fffdc,0x7fffdd,0x7fffde,0xffffeb,0x7fffdf,0xffffec,0xffffed,
    0x3fffd7,0x7fffe0,0xffffee,0x7fffe1,0x7fffe2,0x7fffe3,0x7fffe4,0x1fffdc,0x3fffd8,
    0x7fffe5,0x3fffd9,0x7fffe6,0x7fffe7,0xffffef,0x3fffda,0x1fffdd,0xfffe9,0x3fffdb,
    0x3fffdc,0x7fffe8,0x7fffe9,0x1fffde,0x7fffea,0x3fffdd,0x3fffde,0xfffff0,0x1fffdf,
    0x3fffdf,0x7fffeb,0x7fffec,0x1fffe0,0x1fffe1,0x3fffe0,0x1fffe2,0x7fffed,0x3fffe1,
    0x7fffee,0x7fffef,0xfffea,0x3fffe2,0x3fffe3,0x3fffe4,0x7ffff0,0x3fffe5,0x3fffe6,
    0x7ffff1,0x3ffffe0,0x3ffffe1,0xfffeb,0x7fff1,0x3fffe7,0x7ffff2,0x3fffe8,0x1ffffec,
    0x3ffffe2,0x3ffffe3,0x3ffffe4,0x7ffffde,0x7ffffdf,0x3ffffe5,0xfffff1,0x1ffffed,
    0x7fff2,0x1fffe3,0x3ffffe6,0x7ffffe0,0x7ffffe1,0x3ffffe7,0x7ffffe2,0xfffff2,
    0x1fffe4,0x1fffe5,0x3ffffe8,0x3ffffe9,0xffffffd,0x7ffffe3,0x7ffffe4,0x7ffffe5,
    0xfffec,0xfffff3,0xfffed,0x1fffe6,0x3fffe9,0x1fffe7,0x1fffe8,0x7ffff3,0x3fffea,
    0x3fffeb,0x1ffffee,0x1ffffef,0xfffff4,0xfffff5,0x3ffffea,0x7ffff4,0x3ffffeb,
    0x7ffffe6,0x3ffffec,0x3ffffed,0x7ffffe7,0x7ffffe8,0x7ffffe9,0x7ffffea,0x7ffffeb,
    0xffffffe,0x7ffffec,0x7ffffed,0x7ffffee,0x7ffffef,0x7fffff0,0x3ffffee,0x3fffffff,
];

#[rustfmt::skip]
const HUFFMAN_BITS: [u8; 257] = [
    13,23,28,28,28,28,28,28,28,24,30,28,28,30,28,28,
    28,28,28,28,28,28,30,28,28,28,28,28,28,28,28,28,
    6,10,10,12,13,6,8,11,10,10,8,11,8,6,6,6,
    5,5,5,6,6,6,6,6,6,6,7,8,15,6,12,10,
    13,6,7,7,7,7,7,7,7,7,7,7,7,7,7,7,
    7,7,7,7,7,7,7,7,8,7,8,13,19,13,14,6,
    15,5,6,5,6,5,6,6,6,5,7,7,6,6,6,5,
    6,7,6,5,5,6,7,7,7,7,7,15,11,14,13,28,
    20,22,20,20,22,22,22,23,22,23,23,23,23,23,24,23,
    24,24,22,23,24,23,23,23,23,21,22,23,22,23,23,24,
    22,21,20,22,22,23,23,21,23,22,22,24,21,22,23,23,
    21,21,22,21,23,22,23,23,20,22,22,22,23,22,22,23,
    26,26,20,19,22,23,22,25,26,26,26,27,27,26,24,25,
    19,21,26,27,27,26,27,24,21,21,26,26,28,27,27,27,
    20,24,20,21,22,21,21,23,22,22,25,25,24,24,26,23,
    26,27,26,26,27,27,27,27,27,28,27,27,27,27,27,26,
    30,
];

// =============================================================================
// HTTP/2 Flow Control (RFC 7540 §6.9)
// =============================================================================

/// RFC 7540 default initial window size (65,535 bytes).
pub const DEFAULT_INITIAL_WINDOW_SIZE: u32 = 65_535;

/// When the consumed (unreported) bytes exceed this fraction of the initial
/// window size, a WINDOW_UPDATE is sent. Using half the window keeps the
/// sender from stalling while avoiding excessive WINDOW_UPDATE traffic.
const WINDOW_UPDATE_THRESHOLD_DIVISOR: u32 = 2;

/// Tracks HTTP/2 flow-control receive windows at connection and stream level.
///
/// The receiver (server) decrements windows when DATA frames arrive and sends
/// WINDOW_UPDATE frames when enough data has been consumed to keep the sender
/// from stalling.
#[derive(Debug)]
pub struct H2FlowControl {
    /// Connection-level receive window remaining.
    conn_window: i64,
    /// How many bytes have been consumed at connection level since the last
    /// WINDOW_UPDATE was sent.
    conn_consumed: u32,
    /// The initial window size advertised (or default). Used to compute the
    /// threshold at which a WINDOW_UPDATE should be emitted.
    initial_window_size: u32,
    /// Connection-level send window remaining (peer's receive window).
    send_conn_window: i64,
    /// Per-stream initial send window (from peer's SETTINGS_INITIAL_WINDOW_SIZE).
    peer_initial_window_size: u32,
}

impl H2FlowControl {
    /// Create a new flow-control tracker with the RFC default initial window.
    #[must_use]
    pub fn new() -> Self {
        Self {
            conn_window: i64::from(DEFAULT_INITIAL_WINDOW_SIZE),
            conn_consumed: 0,
            initial_window_size: DEFAULT_INITIAL_WINDOW_SIZE,
            send_conn_window: i64::from(DEFAULT_INITIAL_WINDOW_SIZE),
            peer_initial_window_size: DEFAULT_INITIAL_WINDOW_SIZE,
        }
    }

    /// Update the initial window size (from SETTINGS_INITIAL_WINDOW_SIZE).
    /// This only affects future streams; the connection-level window is
    /// independent of this setting per RFC 7540 §6.9.2.
    pub fn set_initial_window_size(&mut self, size: u32) {
        self.initial_window_size = size;
    }

    /// Record that `n` bytes of DATA payload were received on the connection.
    /// Returns the connection-level WINDOW_UPDATE increment to send, or 0 if
    /// no update is needed yet.
    pub fn data_received_connection(&mut self, n: u32) -> u32 {
        self.conn_window -= i64::from(n);
        self.conn_consumed += n;

        let threshold = self.initial_window_size / WINDOW_UPDATE_THRESHOLD_DIVISOR;
        if self.conn_consumed >= threshold {
            let increment = self.conn_consumed;
            self.conn_window += i64::from(increment);
            self.conn_consumed = 0;
            increment
        } else {
            0
        }
    }

    /// Compute a stream-level WINDOW_UPDATE increment after `total_received`
    /// bytes have been received for a stream. Returns the increment to send,
    /// or 0 if no update is needed.
    ///
    /// For simplicity, the server sends a stream-level WINDOW_UPDATE when the
    /// consumed bytes exceed the threshold. Since streams are short-lived
    /// request bodies, we track this per-call rather than storing per-stream
    /// state.
    pub fn stream_window_update(&self, total_received: u32) -> u32 {
        let threshold = self.initial_window_size / WINDOW_UPDATE_THRESHOLD_DIVISOR;
        if total_received >= threshold {
            total_received
        } else {
            0
        }
    }

    /// The initial window size for new streams.
    #[must_use]
    pub fn initial_window_size(&self) -> u32 {
        self.initial_window_size
    }

    // --- Send-side flow control ---

    /// Set the peer's initial window size (from peer's SETTINGS_INITIAL_WINDOW_SIZE).
    /// This determines the send window for new streams.
    pub fn set_peer_initial_window_size(&mut self, size: u32) {
        self.peer_initial_window_size = size;
    }

    /// The peer's initial window size for new streams (send window).
    #[must_use]
    pub fn peer_initial_window_size(&self) -> u32 {
        self.peer_initial_window_size
    }

    /// The maximum number of bytes we can send on the connection right now.
    #[must_use]
    pub fn send_conn_window(&self) -> i64 {
        self.send_conn_window
    }

    /// Record a WINDOW_UPDATE received from the peer for the connection
    /// (stream_id == 0). Increases the connection-level send window.
    pub fn peer_window_update_connection(&mut self, increment: u32) {
        self.send_conn_window += i64::from(increment);
    }

    /// Consume `n` bytes of the connection-level send window.
    pub fn consume_send_conn_window(&mut self, n: u32) {
        self.send_conn_window -= i64::from(n);
    }
}

impl Default for H2FlowControl {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::future::Future;
    use std::task::Waker;

    const DATA_FRAME: &[u8] = &[0, 0, 4, 0, 1, 0, 0, 0, 3, b'b', b'o', b'd', b'y'];
    const PING_FRAME: &[u8] = &[0, 0, 8, 6, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];

    struct FramingReader {
        bytes: Vec<u8>,
        available: usize,
        consumed: usize,
        eof: bool,
    }

    impl AsyncRead for FramingReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _task: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let reader = self.get_mut();
            let count = (reader.available - reader.consumed).min(buffer.remaining());
            if count == 0 && !reader.eof {
                return Poll::Pending;
            }
            buffer.put_slice(&reader.bytes[reader.consumed..reader.consumed + count]);
            reader.consumed += count;
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Default)]
    struct FramingWriter {
        bytes: Vec<u8>,
        credit: usize,
        flush_blocked: bool,
        zero_write: bool,
        write_error: Option<io::ErrorKind>,
    }

    impl AsyncWrite for FramingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _task: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let writer = self.get_mut();
            if let Some(kind) = writer.write_error.take() {
                return Poll::Ready(Err(io::Error::new(kind, "scripted write failure")));
            }
            if writer.zero_write {
                return Poll::Ready(Ok(0));
            }
            let count = writer.credit.min(bytes.len());
            if count == 0 {
                return Poll::Pending;
            }
            writer.bytes.extend_from_slice(&bytes[..count]);
            writer.credit -= count;
            Poll::Ready(Ok(count))
        }

        fn poll_flush(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.flush_blocked {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll_flush(task)
        }
    }

    struct FramingDuplex {
        input: FramingReader,
        output: FramingWriter,
    }

    impl AsyncRead for FramingDuplex {
        fn poll_read(
            self: Pin<&mut Self>,
            task: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().input).poll_read(task, buffer)
        }
    }

    impl AsyncWrite for FramingDuplex {
        fn poll_write(
            self: Pin<&mut Self>,
            task: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.get_mut().output).poll_write(task, bytes)
        }

        fn poll_flush(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().output).poll_flush(task)
        }

        fn poll_shutdown(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().output).poll_shutdown(task)
        }
    }

    fn reset_duplex(write_credit: usize) -> FramingDuplex {
        let reset = vec![0, 0, 4, 3, 0, 0, 0, 0, 3, 0, 0, 0, 8];
        FramingDuplex {
            input: FramingReader {
                available: reset.len(),
                bytes: reset,
                consumed: 0,
                eof: false,
            },
            output: FramingWriter {
                credit: write_credit,
                ..FramingWriter::default()
            },
        }
    }

    #[test]
    fn blocked_frame_write_receives_reset_at_every_write_boundary() {
        for cut in 0..=DATA_FRAME.len() {
            let mut socket = reset_duplex(cut);
            socket.output.flush_blocked = cut == DATA_FRAME.len();
            let mut rx = Vec::new();
            let mut read_buffer = [0; 8192];
            let mut tx = DATA_FRAME.to_vec();
            let mut offset = 0;
            let mut task = Context::from_waker(Waker::noop());
            let received = poll_flush_or_read_bytes(
                &mut socket,
                &mut rx,
                &mut read_buffer,
                &mut tx,
                &mut offset,
                &mut task,
                16_384,
            );
            assert!(
                matches!(
                    received,
                    Poll::Ready(Ok(Some(frame)))
                        if frame.header.frame_type() == FrameType::RstStream
                            && frame.header.stream_id == 3
                            && frame.payload == 8_u32.to_be_bytes()
                ),
                "reset must not depend on write capacity at offset {cut}"
            );
            assert_eq!(socket.output.bytes, DATA_FRAME[..cut]);
            assert_eq!(tx, DATA_FRAME);
            assert_eq!(offset, cut);

            // After the response future is dropped, its connection still owns
            // the exact bytes required to finish this frame without replay.
            socket.output.credit = DATA_FRAME.len();
            socket.output.flush_blocked = false;
            assert!(matches!(
                poll_flush_or_read_bytes(
                    &mut socket,
                    &mut rx,
                    &mut read_buffer,
                    &mut tx,
                    &mut offset,
                    &mut task,
                    16_384,
                ),
                Poll::Ready(Ok(None))
            ));
            assert_eq!(socket.output.bytes, DATA_FRAME);
            assert!(tx.is_empty());
            assert_eq!(offset, 0);
        }
    }

    #[test]
    fn completed_frame_does_not_consume_the_next_request() {
        let mut socket = reset_duplex(DATA_FRAME.len());
        let mut rx = Vec::new();
        let mut read_buffer = [0; 8192];
        let mut tx = DATA_FRAME.to_vec();
        let mut offset = 0;
        let mut task = Context::from_waker(Waker::noop());
        assert!(matches!(
            poll_flush_or_read_bytes(
                &mut socket,
                &mut rx,
                &mut read_buffer,
                &mut tx,
                &mut offset,
                &mut task,
                16_384,
            ),
            Poll::Ready(Ok(None))
        ));
        assert_eq!(socket.input.consumed, 0);
        assert_eq!(socket.output.bytes, DATA_FRAME);
    }

    #[test]
    fn reset_during_header_block_keeps_continuations_contiguous() {
        let block: Vec<u8> = (0..=255).cycle().take(2 * 16_384 + 17).collect();
        for end_stream in [false, true] {
            for cut in [0, 1, 8, 9, 16_384 + 8, 16_384 + 9, 16_384 + 18, 32_780] {
                let mut tx = Vec::new();
                append_header_block(&mut tx, 3, end_stream, &block).unwrap();
                let expected_headers = tx.clone();
                let mut socket = reset_duplex(cut);
                let mut rx = Vec::new();
                let mut read_buffer = [0; 8192];
                let mut offset = 0;
                let mut task = Context::from_waker(Waker::noop());
                assert!(matches!(
                    poll_flush_or_read_bytes(
                        &mut socket,
                        &mut rx,
                        &mut read_buffer,
                        &mut tx,
                        &mut offset,
                        &mut task,
                        16_384,
                    ),
                    Poll::Ready(Ok(Some(frame))) if frame.header.frame_type() == FrameType::RstStream
                ));
                assert_eq!(offset, cut);
                assert_eq!(tx, expected_headers);
                socket.output.credit = tx.len();
                assert!(matches!(
                    poll_flush_or_read_bytes(
                        &mut socket,
                        &mut rx,
                        &mut read_buffer,
                        &mut tx,
                        &mut offset,
                        &mut task,
                        16_384,
                    ),
                    Poll::Ready(Ok(None))
                ));
                append_frame(&mut tx, FrameType::Ping, 1, 0, b"afterrst").unwrap();
                socket.output.credit = tx.len();
                assert!(
                    poll_flush_frame_bytes(&mut socket, &mut tx, &mut offset, &mut task,)
                        .is_ready()
                );

                let mut wire = FramingReader {
                    available: socket.output.bytes.len(),
                    bytes: socket.output.bytes,
                    consumed: 0,
                    eof: true,
                };
                let mut received_block = Vec::new();
                for index in 0..3 {
                    let Poll::Ready(Ok(frame)) = poll_read_frame_bytes(
                        &mut wire,
                        &mut rx,
                        &mut read_buffer,
                        &mut task,
                        16_384,
                    ) else {
                        panic!("invalid retained header frame at cut {cut}");
                    };
                    assert_eq!(frame.header.stream_id, 3);
                    assert_eq!(
                        frame.header.frame_type(),
                        if index == 0 {
                            FrameType::Headers
                        } else {
                            FrameType::Continuation
                        }
                    );
                    assert_eq!(frame.header.flags & 1 != 0, index == 0 && end_stream);
                    assert_eq!(frame.header.flags & 4 != 0, index == 2);
                    received_block.extend(frame.payload);
                }
                assert_eq!(received_block, block);
                let Poll::Ready(Ok(ping)) =
                    poll_read_frame_bytes(&mut wire, &mut rx, &mut read_buffer, &mut task, 16_384)
                else {
                    panic!("missing control after complete header block");
                };
                assert_eq!(ping.header.frame_type(), FrameType::Ping);
                assert_eq!(ping.header.flags, 1);
                assert_eq!(ping.payload, b"afterrst");
                assert!(rx.is_empty());
                assert_eq!(wire.consumed, wire.available);
            }
        }
    }

    #[test]
    fn frame_read_survives_cancellation_at_every_byte_boundary() {
        for first_read in 0..DATA_FRAME.len() {
            let mut input = FramingReader {
                bytes: [DATA_FRAME, PING_FRAME].concat(),
                available: first_read,
                consumed: 0,
                eof: false,
            };
            let mut buffered = Vec::new();
            let mut read_buffer = [0_u8; 8192];
            let mut task = Context::from_waker(Waker::noop());
            {
                let mut read = Box::pin(poll_fn(|task| {
                    poll_read_frame_bytes(&mut input, &mut buffered, &mut read_buffer, task, 16_384)
                }));
                assert!(read.as_mut().poll(&mut task).is_pending());
                // Drop the read future as a simultaneous handler completion would.
            }
            assert_eq!(buffered, DATA_FRAME[..first_read]);

            input.available = input.bytes.len();
            let frame = match poll_read_frame_bytes(
                &mut input,
                &mut buffered,
                &mut read_buffer,
                &mut task,
                16_384,
            ) {
                Poll::Ready(Ok(frame)) => frame,
                other => panic!("frame was lost at byte {first_read}: {other:?}"),
            };
            assert_eq!(frame.header.frame_type(), FrameType::Data);
            assert_eq!(frame.header.stream_id, 3);
            assert_eq!(frame.header.flags, 1);
            assert_eq!(frame.payload, b"body");
            assert_eq!(buffered, PING_FRAME);

            let next = match poll_read_frame_bytes(
                &mut input,
                &mut buffered,
                &mut read_buffer,
                &mut task,
                16_384,
            ) {
                Poll::Ready(Ok(frame)) => frame,
                other => panic!("following frame was lost: {other:?}"),
            };
            assert_eq!(next.header.frame_type(), FrameType::Ping);
            assert_eq!(next.header.stream_id, 0);
            assert_eq!(next.payload, [1, 2, 3, 4, 5, 6, 7, 8]);
            assert!(buffered.is_empty());
        }
    }

    #[test]
    fn frame_read_rejects_oversize_before_waiting_for_payload() {
        let header = vec![0, 64, 1, 0, 0, 0, 0, 0, 1];
        let mut input = FramingReader {
            available: header.len(),
            bytes: header.clone(),
            consumed: 0,
            eof: false,
        };
        let mut buffered = Vec::new();
        let mut read_buffer = [0_u8; 8192];
        let mut task = Context::from_waker(Waker::noop());
        assert!(matches!(
            poll_read_frame_bytes(
                &mut input,
                &mut buffered,
                &mut read_buffer,
                &mut task,
                16_384,
            ),
            Poll::Ready(Err(Http2Error::Protocol(
                "frame length exceeds max_frame_size"
            )))
        ));
        assert_eq!(buffered, header);
    }

    #[test]
    fn frame_read_retains_partial_header_and_payload_on_eof() {
        for available in [5, DATA_FRAME.len() - 1] {
            let mut input = FramingReader {
                bytes: DATA_FRAME.to_vec(),
                available,
                consumed: 0,
                eof: true,
            };
            let mut buffered = Vec::new();
            let mut read_buffer = [0_u8; 8192];
            let mut task = Context::from_waker(Waker::noop());
            assert!(matches!(
                poll_read_frame_bytes(
                    &mut input,
                    &mut buffered,
                    &mut read_buffer,
                    &mut task,
                    16_384,
                ),
                Poll::Ready(Err(Http2Error::Io(error)))
                    if error.kind() == io::ErrorKind::UnexpectedEof
            ));
            assert_eq!(buffered, DATA_FRAME[..available]);
        }
    }

    #[test]
    fn frame_write_survives_cancellation_at_every_byte_boundary() {
        for first_write in 0..DATA_FRAME.len() {
            let mut output = FramingWriter {
                credit: first_write,
                ..FramingWriter::default()
            };
            let mut pending = DATA_FRAME.to_vec();
            let mut offset = 0;
            let mut task = Context::from_waker(Waker::noop());
            {
                let mut write = Box::pin(poll_fn(|task| {
                    poll_flush_frame_bytes(&mut output, &mut pending, &mut offset, task)
                }));
                assert!(write.as_mut().poll(&mut task).is_pending());
                // Drop only the future; the connection retains bytes and offset.
            }
            assert_eq!(output.bytes, DATA_FRAME[..first_write]);
            assert_eq!(offset, first_write);
            assert_eq!(pending, DATA_FRAME);

            output.credit = DATA_FRAME.len();
            assert!(matches!(
                poll_flush_frame_bytes(&mut output, &mut pending, &mut offset, &mut task),
                Poll::Ready(Ok(()))
            ));
            assert_eq!(output.bytes, DATA_FRAME);
            assert!(pending.is_empty());
            assert_eq!(offset, 0);

            // A subsequent frame starts exactly at its header, without replay.
            pending.extend_from_slice(PING_FRAME);
            output.credit = PING_FRAME.len();
            assert!(matches!(
                poll_flush_frame_bytes(&mut output, &mut pending, &mut offset, &mut task),
                Poll::Ready(Ok(()))
            ));
            assert_eq!(output.bytes, [DATA_FRAME, PING_FRAME].concat());
        }
    }

    #[test]
    fn frame_write_survives_cancelled_flush_without_replaying_bytes() {
        let mut output = FramingWriter {
            credit: DATA_FRAME.len(),
            flush_blocked: true,
            ..FramingWriter::default()
        };
        let mut pending = DATA_FRAME.to_vec();
        let mut offset = 0;
        let mut task = Context::from_waker(Waker::noop());
        {
            let mut write = Box::pin(poll_fn(|task| {
                poll_flush_frame_bytes(&mut output, &mut pending, &mut offset, task)
            }));
            assert!(write.as_mut().poll(&mut task).is_pending());
        }
        assert_eq!(output.bytes, DATA_FRAME);
        assert_eq!(offset, DATA_FRAME.len());
        assert_eq!(pending, DATA_FRAME);

        output.flush_blocked = false;
        assert!(matches!(
            poll_flush_frame_bytes(&mut output, &mut pending, &mut offset, &mut task),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(output.bytes, DATA_FRAME);
        assert!(pending.is_empty());
        assert_eq!(offset, 0);
    }

    #[test]
    fn frame_write_preserves_progress_on_zero_write_and_io_failure() {
        for zero_write in [true, false] {
            let mut output = FramingWriter {
                credit: 5,
                ..FramingWriter::default()
            };
            let mut pending = DATA_FRAME.to_vec();
            let mut offset = 0;
            let mut task = Context::from_waker(Waker::noop());
            assert!(
                poll_flush_frame_bytes(&mut output, &mut pending, &mut offset, &mut task)
                    .is_pending()
            );
            output.zero_write = zero_write;
            output.write_error = (!zero_write).then_some(io::ErrorKind::BrokenPipe);
            let expected = if zero_write {
                io::ErrorKind::WriteZero
            } else {
                io::ErrorKind::BrokenPipe
            };
            assert!(matches!(
                poll_flush_frame_bytes(&mut output, &mut pending, &mut offset, &mut task),
                Poll::Ready(Err(Http2Error::Io(error))) if error.kind() == expected
            ));
            assert_eq!(output.bytes, DATA_FRAME[..5]);
            assert_eq!(offset, 5);
            assert_eq!(pending, DATA_FRAME);
        }
    }

    #[test]
    fn hpack_rfc_vector_first_request() {
        // RFC 7541 C.2.1 "First Request" header block.
        let block: [u8; 17] = [
            0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab,
            0x90, 0xf4, 0xff,
        ];
        let mut dec = HpackDecoder::new();
        let headers = dec.decode(&block).unwrap();

        assert!(headers.contains(&(b":method".to_vec(), b"GET".to_vec())));
        assert!(headers.contains(&(b":scheme".to_vec(), b"http".to_vec())));
        assert!(headers.contains(&(b":path".to_vec(), b"/".to_vec())));
        assert!(headers.contains(&(b":authority".to_vec(), b"www.example.com".to_vec())));
    }

    #[test]
    fn hpack_rejects_eos_symbol() {
        // A single EOS symbol (all-ones 30-bit code) is invalid. Construct a buffer
        // that decodes to EOS by providing exactly the EOS code bytes.
        //
        // EOS code = 0x3fffffff (30 bits). Provide it as 4 bytes with huffman flag.
        let buf: [u8; 5] = [0x80 | 4, 0xff, 0xff, 0xff, 0xff];
        let res = decode_string(&buf, usize::MAX);
        assert!(matches!(res, Err(HpackError::InvalidHuffman)));
    }

    #[test]
    fn hpack_header_budget_stops_before_decoding_later_fields() {
        // Static index 2 is ":method: GET": 7 + 3 + 32 decoded bytes.
        let mut decoder = HpackDecoder::new();
        decoder.set_max_header_list_size(84);
        assert_eq!(decoder.decode(&[0x82, 0x82]).unwrap().len(), 2);
        decoder.set_max_header_list_size(83);
        assert_eq!(
            decoder.decode(&[0x82, 0x82, 0x80]),
            Err(HpackError::HeaderListTooLarge),
            "stop at the oversized second field before the invalid third index"
        );

        // The budget is per header block, not accumulated across requests.
        decoder.set_max_header_list_size(42);
        assert_eq!(decoder.decode(&[0x82]).unwrap().len(), 1);
        assert_eq!(decoder.decode(&[0x82]).unwrap().len(), 1);
        decoder.set_max_header_list_size(0);
        assert!(decoder.decode(&[]).unwrap().is_empty());
        assert_eq!(decoder.decode(&[0x82]), Err(HpackError::HeaderListTooLarge));
    }

    #[test]
    fn hpack_dynamic_index_cannot_expand_past_the_header_budget() {
        let value = vec![b'a'; 96];
        let mut literal = vec![0x40];
        encode_string(&mut literal, b"x");
        encode_string(&mut literal, &value);
        let mut decoder = HpackDecoder::new();
        assert_eq!(
            decoder.decode(&literal).unwrap(),
            vec![(b"x".to_vec(), value.clone())]
        );

        // Dynamic index 62 expands one wire byte into a 129-byte field.
        decoder.set_max_header_list_size(129);
        assert_eq!(
            decoder.decode(&[0xbe]).unwrap(),
            vec![(b"x".to_vec(), value)]
        );
        decoder.set_max_header_list_size(128);
        assert_eq!(
            decoder.decode(&[0xbe, 0x80]),
            Err(HpackError::HeaderListTooLarge)
        );
        assert_eq!(decoder.dynamic_size, 129);
    }

    #[test]
    fn hpack_literal_limits_apply_before_values_or_dynamic_insertion() {
        // Literal names, indexed names, never-indexed fields, and incremental
        // indexing all share the same decoded name/value budget.
        for prefix in [0x00, 0x10, 0x40] {
            let mut block = vec![prefix];
            encode_string(&mut block, b"x");
            encode_string(&mut block, b"abcd");
            let mut decoder = HpackDecoder::new();
            decoder.set_max_header_list_size(37);
            assert_eq!(
                decoder.decode(&block).unwrap(),
                vec![(b"x".to_vec(), b"abcd".to_vec())]
            );

            let mut decoder = HpackDecoder::new();
            decoder.set_max_header_list_size(36);
            block.push(0x80);
            assert_eq!(decoder.decode(&block), Err(HpackError::HeaderListTooLarge));
            assert!(
                decoder.dynamic.is_empty(),
                "an oversized incremental literal must not enter the table"
            );
        }

        let mut decoder = HpackDecoder::new();
        decoder.set_max_header_list_size(33);
        assert_eq!(
            decoder.decode(&[0x00, 0x04, b'n', b'a', b'm', b'e']),
            Err(HpackError::HeaderListTooLarge),
            "an oversized name must fail before reading the missing value"
        );
        decoder.set_max_header_list_size(41);
        for prefix in [0x01, 0x11, 0x41] {
            assert_eq!(
                decoder.decode(&[prefix]),
                Err(HpackError::HeaderListTooLarge),
                "the ten-byte indexed :authority name exceeds the nine-byte budget"
            );
        }
    }

    #[test]
    fn hpack_huffman_expansion_obeys_the_decoded_value_budget() {
        // RFC 7541 C.4 encodes "www.example.com" in twelve Huffman bytes.
        let authority = [
            0x01, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff,
        ];
        let mut decoder = HpackDecoder::new();
        decoder.set_max_header_list_size(57);
        assert_eq!(
            decoder.decode(&authority).unwrap(),
            vec![(b":authority".to_vec(), b"www.example.com".to_vec())]
        );
        decoder.set_max_header_list_size(56);
        assert_eq!(
            decoder.decode(&authority),
            Err(HpackError::HeaderListTooLarge),
            "the fifteen decoded bytes count even though only twelve were encoded"
        );

        // Eight five-bit '0' symbols fit in five zero bytes with no padding.
        let compressed = [0x85, 0, 0, 0, 0, 0];
        assert_eq!(
            decode_string(&compressed, 8).unwrap(),
            (b"00000000".to_vec(), compressed.len())
        );
        assert_eq!(
            decode_string(&compressed, 7),
            Err(HpackError::HeaderListTooLarge)
        );
        assert_eq!(
            decode_string(&[4, b'a', b'b', b'c', b'd'], 3),
            Err(HpackError::HeaderListTooLarge)
        );
    }

    #[test]
    fn hpack_table_can_shrink_and_regrow_only_to_the_local_ceiling() {
        let mut decoder = HpackDecoder::new();
        assert_eq!(
            decoder.decode(&[0x40, 1, b'x', 1, b'a']).unwrap(),
            vec![(b"x".to_vec(), b"a".to_vec())]
        );
        assert!(decoder.decode(&[0x20]).unwrap().is_empty());
        assert_eq!(decoder.decode(&[0xbe]), Err(HpackError::InvalidIndex));

        // Shrink to zero, then regrow to the original 4096-byte allowance.
        assert_eq!(
            decoder
                .decode(&[0x20, 0x3f, 0xe1, 0x1f, 0x40, 1, b'x', 1, b'b'])
                .unwrap(),
            vec![(b"x".to_vec(), b"b".to_vec())]
        );
        assert_eq!(
            decoder.decode(&[0xbe]).unwrap(),
            vec![(b"x".to_vec(), b"b".to_vec())]
        );
        assert_eq!(
            decoder.decode(&[0x3f, 0xe2, 0x1f]),
            Err(HpackError::DynamicTableSizeUpdateOutOfRange)
        );

        decoder.set_dynamic_table_max_size(128);
        assert!(decoder.decode(&[0x20, 0x3f, 0x61]).unwrap().is_empty());
        assert_eq!(decoder.dynamic_max_size, 128);
        assert_eq!(
            decoder.decode(&[0x3f, 0x62]),
            Err(HpackError::DynamicTableSizeUpdateOutOfRange)
        );
    }

    #[test]
    fn hpack_table_size_updates_are_rejected_after_a_header() {
        for block in [
            vec![0x82, 0x20],
            vec![0x40, 1, b'x', 1, b'a', 0x20],
            vec![0x00, 1, b'x', 1, b'a', 0x20],
        ] {
            let mut decoder = HpackDecoder::new();
            assert_eq!(
                decoder.decode(&block),
                Err(HpackError::DynamicTableSizeUpdateAfterHeader)
            );
            assert_eq!(
                decoder.dynamic_max_size, 4096,
                "the rejected late update must not resize the table"
            );
        }
        let mut decoder = HpackDecoder::new();
        assert_eq!(
            decoder.decode(&[0x20, 0x82]).unwrap(),
            vec![(b":method".to_vec(), b"GET".to_vec())]
        );
        assert_eq!(
            decoder.decode(&[0x3f, 0xe1, 0x1f, 0x82]).unwrap().len(),
            1,
            "a new header block can start with a size update again"
        );
    }

    #[test]
    fn hpack_huffman_padding_must_be_an_eos_prefix_of_at_most_seven_bits() {
        assert!(huffman_decode(&[], usize::MAX).unwrap().is_empty());
        assert_eq!(huffman_decode(&[0x1f], usize::MAX).unwrap(), b"a".to_vec());
        // Five five-bit 'a' codes, followed by exactly seven EOS-prefix bits.
        assert_eq!(
            huffman_decode(&[0x18, 0xc6, 0x31, 0xff], usize::MAX).unwrap(),
            b"aaaaa".to_vec()
        );
        for encoded in [
            &[0xff][..],
            &[0xff, 0xff][..],
            &[0xff, 0xff, 0xff][..],
            &[0x1f, 0xff][..],
            &[0x18][..],
        ] {
            assert_eq!(
                huffman_decode(encoded, usize::MAX),
                Err(HpackError::InvalidHuffman),
                "invalid Huffman padding: {encoded:?}"
            );
        }
    }

    #[test]
    fn hpack_integer_rejects_shift_and_add_overflow_without_panicking() {
        for prefix in [1, 5, 7, 8] {
            for value in [0, 1, 127, 128, usize::MAX - 1, usize::MAX] {
                let mut encoded = Vec::new();
                encode_integer(&mut encoded, 0, prefix, value);
                assert_eq!(decode_integer(&encoded, prefix), Ok((value, encoded.len())));
            }
        }

        let groups = (usize::BITS - 1) / 7;
        let remaining_bits = usize::BITS - groups * 7;
        let mut shifted_out = vec![0x7f];
        shifted_out.extend(std::iter::repeat_n(0x80, usize::try_from(groups).unwrap()));
        shifted_out.push(1u8 << remaining_bits);
        assert_eq!(
            decode_integer(&shifted_out, 7),
            Err(HpackError::InvalidInteger),
            "a nonzero chunk shifted beyond usize must not silently become zero"
        );

        let mut addition_overflow = Vec::new();
        encode_integer(&mut addition_overflow, 0, 7, usize::MAX);
        addition_overflow[1] += 1;
        assert_eq!(
            decode_integer(&addition_overflow, 7),
            Err(HpackError::InvalidInteger)
        );
        let overlong = vec![0xff; usize::try_from(usize::BITS.div_ceil(7)).unwrap() + 2];
        assert_eq!(
            decode_integer(&overlong, 7),
            Err(HpackError::InvalidInteger)
        );
        assert_eq!(
            decode_integer(&[0x7f, 0x80], 7),
            Err(HpackError::InvalidInteger)
        );
    }

    #[test]
    fn preface_constant_matches_rfc() {
        assert_eq!(PREFACE, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        assert_eq!(PREFACE.len(), 24);
    }

    #[test]
    fn flow_control_no_update_below_threshold() {
        let mut fc = H2FlowControl::new();
        // Receive 1000 bytes — well below half of 65535.
        let increment = fc.data_received_connection(1000);
        assert_eq!(increment, 0);
    }

    #[test]
    fn flow_control_emits_update_at_threshold() {
        let mut fc = H2FlowControl::new();
        // Threshold is 65535 / 2 = 32767. Receive exactly that amount.
        let increment = fc.data_received_connection(32_767);
        assert_eq!(increment, 32_767);
    }

    #[test]
    fn flow_control_accumulates_across_calls() {
        let mut fc = H2FlowControl::new();
        // Two small receives that together exceed threshold.
        assert_eq!(fc.data_received_connection(20_000), 0);
        assert_eq!(fc.data_received_connection(20_000), 40_000);
    }

    #[test]
    fn flow_control_resets_consumed_after_update() {
        let mut fc = H2FlowControl::new();
        assert_eq!(fc.data_received_connection(40_000), 40_000);
        // After reset, small amounts should not trigger again.
        assert_eq!(fc.data_received_connection(1_000), 0);
    }

    #[test]
    fn flow_control_stream_below_threshold() {
        let fc = H2FlowControl::new();
        assert_eq!(fc.stream_window_update(1_000), 0);
    }

    #[test]
    fn flow_control_stream_at_threshold() {
        let fc = H2FlowControl::new();
        assert_eq!(fc.stream_window_update(32_767), 32_767);
    }

    #[test]
    fn flow_control_custom_initial_window() {
        let mut fc = H2FlowControl::new();
        fc.set_initial_window_size(100_000);
        // Threshold is now 50_000.
        assert_eq!(fc.data_received_connection(49_999), 0);
        assert_eq!(fc.data_received_connection(1), 50_000);
    }
}
