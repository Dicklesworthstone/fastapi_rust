//! WebSocket protocol support (RFC 6455).
//!
//! This module provides:
//! - WebSocket handshake helpers (`Sec-WebSocket-Accept`)
//! - A minimal frame codec (mask/unmask, ping/pong/close, text/binary)
//!
//! Design constraints for this project:
//! - No Tokio
//! - Minimal dependencies (implement SHA1 + base64 locally)
//! - Cancel-correct: all I/O is async and can be cancelled via asupersync

use asupersync::io::{AsyncRead, AsyncWrite, ReadBuf};
use asupersync::net::TcpStream;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

/// The GUID used for computing `Sec-WebSocket-Accept`.
pub const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_TEXT_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CONTROL_PAYLOAD_BYTES: usize = 125;
const MAX_CLOSE_REASON_BYTES: usize = 123;
const MAX_FRAMES_PER_POLL: usize = 32;
const MAX_IO_OPERATIONS_PER_POLL: usize = 32;
const CLOSE_CODE_PROTOCOL_ERROR: u16 = 1002;
const CLOSE_CODE_UNSUPPORTED_DATA: u16 = 1003;
const CLOSE_CODE_INVALID_PAYLOAD: u16 = 1007;
const CLOSE_CODE_MESSAGE_TOO_BIG: u16 = 1009;

/// WebSocket handshake error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSocketHandshakeError {
    /// Missing required header.
    MissingHeader(&'static str),
    /// Invalid base64 in `Sec-WebSocket-Key`.
    InvalidKeyBase64,
    /// Invalid key length (decoded bytes must be 16).
    InvalidKeyLength { decoded_len: usize },
}

impl std::fmt::Display for WebSocketHandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingHeader(h) => write!(f, "missing required websocket header: {h}"),
            Self::InvalidKeyBase64 => write!(f, "invalid Sec-WebSocket-Key (base64 decode failed)"),
            Self::InvalidKeyLength { decoded_len } => write!(
                f,
                "invalid Sec-WebSocket-Key (decoded length {decoded_len}, expected 16)"
            ),
        }
    }
}

impl std::error::Error for WebSocketHandshakeError {}

/// Compute `Sec-WebSocket-Accept` from `Sec-WebSocket-Key` (RFC 6455).
///
/// Validates that the key is base64 and decodes to 16 bytes (as required by RFC 6455).
pub fn websocket_accept_from_key(key: &str) -> Result<String, WebSocketHandshakeError> {
    let key = key.trim();
    if key.is_empty() {
        return Err(WebSocketHandshakeError::MissingHeader("sec-websocket-key"));
    }

    let decoded = base64_decode(key).ok_or(WebSocketHandshakeError::InvalidKeyBase64)?;
    if decoded.len() != 16 {
        return Err(WebSocketHandshakeError::InvalidKeyLength {
            decoded_len: decoded.len(),
        });
    }

    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());

    let digest = sha1(&input);
    Ok(base64_encode(&digest))
}

/// WebSocket opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OpCode {
    Continuation = 0x0,
    Text = 0x1,
    Binary = 0x2,
    Close = 0x8,
    Ping = 0x9,
    Pong = 0xA,
}

impl OpCode {
    /// Parse a four-bit WebSocket opcode.
    #[must_use]
    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            0x0 => Some(Self::Continuation),
            0x1 => Some(Self::Text),
            0x2 => Some(Self::Binary),
            0x8 => Some(Self::Close),
            0x9 => Some(Self::Ping),
            0xA => Some(Self::Pong),
            _ => None,
        }
    }

    /// Return the opcode's wire value.
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    /// Whether this is a close, ping, or pong control frame.
    #[must_use]
    pub const fn is_control(self) -> bool {
        matches!(self, Self::Close | Self::Ping | Self::Pong)
    }
}

/// A single WebSocket frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub fin: bool,
    pub opcode: OpCode,
    pub payload: Vec<u8>,
}

impl Frame {
    /// Build a validated close frame, truncating the reason on a UTF-8 boundary.
    pub fn close(code: u16, reason: Option<&str>) -> Result<Self, WebSocketError> {
        Ok(Self {
            fin: true,
            opcode: OpCode::Close,
            payload: build_close_payload(code, reason)?,
        })
    }
}

/// A complete application message or the peer's closing handshake.
///
/// Text and binary messages may span multiple frames. Ping and pong frames are
/// handled by [`WebSocket::read_message`] without interrupting those messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Text(String),
    Binary(Vec<u8>),
    /// The optional status code and UTF-8 reason supplied by the peer.
    Close(Option<u16>, Option<String>),
}

/// WebSocket protocol error.
#[derive(Debug)]
pub enum WebSocketError {
    Io(io::Error),
    Protocol(&'static str),
    Utf8(std::str::Utf8Error),
    MessageTooLarge { size: usize, limit: usize },
}

impl std::fmt::Display for WebSocketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "websocket I/O error: {e}"),
            Self::Protocol(msg) => write!(f, "websocket protocol error: {msg}"),
            Self::Utf8(e) => write!(f, "invalid utf-8 in websocket text frame: {e}"),
            Self::MessageTooLarge { size, limit } => {
                write!(
                    f,
                    "websocket message too large: {size} bytes (limit {limit})"
                )
            }
        }
    }
}

impl std::error::Error for WebSocketError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Utf8(e) => Some(e),
            Self::Protocol(_) | Self::MessageTooLarge { .. } => None,
        }
    }
}

impl From<io::Error> for WebSocketError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<std::str::Utf8Error> for WebSocketError {
    fn from(e: std::str::Utf8Error) -> Self {
        Self::Utf8(e)
    }
}

/// Subprotocols from the original opening handshake. Middleware may rewrite
/// request headers, but the peer can only accept a protocol it offered.
#[derive(Default)]
pub(crate) struct OfferedSubprotocols(std::collections::BTreeSet<String>);

pub(crate) fn valid_subprotocol(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_\x60|~".contains(&byte)
    })
}

impl OfferedSubprotocols {
    pub(crate) fn parse<'a>(fields: impl Iterator<Item = &'a [u8]>) -> Option<Self> {
        let mut offers = Self::default();
        for field in fields {
            for value in std::str::from_utf8(field).ok()?.split(',') {
                let token = value.trim_matches([' ', '\t']);
                if !valid_subprotocol(token) || !offers.0.insert(token.to_owned()) {
                    return None;
                }
            }
        }
        Some(offers)
    }

    pub(crate) fn preferred(&self, protocols: &[String]) -> Option<String> {
        protocols.iter().find(|protocol| self.0.contains(*protocol)).cloned()
    }

    /// Return the negotiated token or an error if middleware produced an invalid 101.
    pub(crate) fn selection<'a>(
        &self,
        mut fields: impl Iterator<Item = &'a [u8]>,
        required: Option<&str>,
    ) -> Result<Option<String>, ()> {
        let selected = fields.next().map(|bytes| {
            let token = std::str::from_utf8(bytes).map_err(|_| ())?.trim_matches([' ', '\t']);
            self.0.get(token).cloned().ok_or(())
        }).transpose()?;
        if fields.next().is_some() || required.is_some_and(|token| Some(token) != selected.as_deref()) {
            return Err(());
        }
        Ok(selected)
    }
}

/// A WebSocket connection (server-side).
///
/// Notes:
/// - Server -> client frames are not masked.
/// - Client -> server frames must be masked (enforced).
/// - Native asupersync I/O can be supplied directly; the default transport is TCP.
#[derive(Debug)]
pub struct WebSocket<S = TcpStream> {
    stream: S,
    rx: Vec<u8>,
    tx: PendingFrame,
    incoming: IncomingMessages,
    pub(crate) subprotocol: Option<String>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WebSocket<S> {
    /// Create a websocket from native I/O and an optional prefix of already-buffered bytes.
    #[must_use]
    pub fn new(stream: S, buffered: Vec<u8>) -> Self {
        Self::with_receive_limits(
            stream,
            buffered,
            MAX_TEXT_MESSAGE_BYTES,
            MAX_TEXT_MESSAGE_BYTES,
        )
    }

    /// Create a connection with independent frame and complete-message limits.
    ///
    /// Frame lengths and remaining message capacity are checked from the header
    /// before buffering a payload. Control frames retain their RFC 6455 limit.
    /// Raw frame reads apply the frame limit without assembling a message.
    #[must_use]
    pub fn with_receive_limits(
        stream: S,
        buffered: Vec<u8>,
        max_frame_size: usize,
        max_message_size: usize,
    ) -> Self {
        Self {
            stream,
            rx: buffered,
            tx: PendingFrame::default(),
            incoming: IncomingMessages {
                max_frame_size,
                max_message_size,
                ..IncomingMessages::default()
            },
            subprotocol: None,
        }
    }

    /// The subprotocol agreed with the peer during this session’s opening handshake.
    #[must_use]
    pub fn subprotocol(&self) -> Option<&str> {
        self.subprotocol.as_deref()
    }

    /// Read the next frame, retaining incomplete bytes if this future is cancelled.
    ///
    /// A previously cancelled write is flushed before receiving another frame.
    /// Raw frame reads cannot interrupt an unfinished message-level read.
    pub async fn read_frame(&mut self) -> Result<Frame, WebSocketError> {
        if self.incoming.fragment.is_some() || self.incoming.ready.is_some() || self.incoming.closed
        {
            return Err(WebSocketError::Protocol(
                "message reader has pending or closed state",
            ));
        }
        self.read_wire_frame().await
    }

    async fn read_wire_frame(&mut self) -> Result<Frame, WebSocketError> {
        self.flush().await?;
        let limits = FrameLimits {
            frame: self.incoming.max_frame_size,
            message: None,
        };
        poll_fn(|task| poll_wire_frame(&mut self.stream, &mut self.rx, limits, task)).await
    }

    /// Write a frame to the peer (server-side, unmasked).
    ///
    /// Once queued, a frame stays owned by the connection if this future is
    /// cancelled. Call [`Self::flush`] to finish it without sending it twice.
    /// A later write finishes the previous frame before queueing the new one.
    pub async fn write_frame(&mut self, frame: &Frame) -> Result<(), WebSocketError> {
        validate_outgoing_frame(frame)?;
        self.flush().await?;
        if self.incoming.closed && frame.opcode != OpCode::Close {
            return Err(WebSocketError::Protocol("websocket closed"));
        }
        self.tx.queue(frame)?;
        self.flush().await
    }

    /// Finish a queued frame without replaying bytes from a cancelled write.
    /// Interrupted writes or flushes retain their progress and can be retried.
    pub async fn flush(&mut self) -> Result<(), WebSocketError> {
        poll_fn(|task| self.tx.poll_flush(&mut self.stream, task)).await
    }

    /// Read a complete text, binary, or close message.
    ///
    /// Fragment buffers, automatic pong replies, and close/error outcomes stay
    /// owned by the connection if this future is cancelled. A subsequent message
    /// read resumes that work. Messages default to a 64 MiB aggregate limit.
    /// The peer's close is acknowledged once and returned as [`Message::Close`];
    /// later reads return a closed-connection error.
    /// Runs of control frames or fragments periodically yield to let cancellation
    /// and other connections make progress, even when input is already buffered.
    pub async fn read_message(&mut self) -> Result<Message, WebSocketError> {
        self.read_message_as(None).await
    }

    /// Convenience: read a text message.
    pub async fn read_text(&mut self) -> Result<String, WebSocketError> {
        self.read_text_or_close()
            .await?
            .ok_or(WebSocketError::Protocol("websocket closed"))
    }

    /// Convenience: read a text message, transparently handling ping/pong/close.
    ///
    /// Behavior:
    /// - `Ping` frames are answered with `Pong` (same payload) and ignored.
    /// - `Pong` frames are ignored.
    /// - `Close` frames are replied to with a `Close` echo and return `Ok(None)`.
    /// - Any non-text data frame returns a protocol error.
    pub async fn read_text_or_close(&mut self) -> Result<Option<String>, WebSocketError> {
        match self.read_message_as(Some(OpCode::Text)).await? {
            Message::Text(text) => Ok(Some(text)),
            Message::Close(_, _) => Ok(None),
            Message::Binary(_) => Err(WebSocketError::Protocol("expected text message")),
        }
    }

    /// Read a complete binary message, transparently handling control frames.
    pub async fn read_bytes(&mut self) -> Result<Vec<u8>, WebSocketError> {
        self.read_bytes_or_close()
            .await?
            .ok_or(WebSocketError::Protocol("websocket closed"))
    }

    /// Read a binary message or return `None` after acknowledging the peer's close.
    /// A text message is rejected with close code 1003 (unsupported data).
    pub async fn read_bytes_or_close(&mut self) -> Result<Option<Vec<u8>>, WebSocketError> {
        match self.read_message_as(Some(OpCode::Binary)).await? {
            Message::Binary(bytes) => Ok(Some(bytes)),
            Message::Close(_, _) => Ok(None),
            Message::Text(_) => Err(WebSocketError::Protocol("expected binary message")),
        }
    }

    async fn read_message_as(
        &mut self,
        expected: Option<OpCode>,
    ) -> Result<Message, WebSocketError> {
        poll_fn(|task| {
            poll_read_message(
                &mut self.stream,
                &mut self.rx,
                &mut self.tx,
                &mut self.incoming,
                expected,
                task,
            )
        })
        .await
    }

    /// Send a `Pong` control frame (server-side, unmasked).
    pub async fn send_pong(&mut self, payload: &[u8]) -> Result<(), WebSocketError> {
        if payload.len() > MAX_CONTROL_PAYLOAD_BYTES {
            return Err(WebSocketError::Protocol("pong payload too large"));
        }
        let frame = Frame {
            fin: true,
            opcode: OpCode::Pong,
            payload: payload.to_vec(),
        };
        self.write_frame(&frame).await
    }

    /// Convenience: send a text message.
    pub async fn send_text(&mut self, text: &str) -> Result<(), WebSocketError> {
        let frame = Frame {
            fin: true,
            opcode: OpCode::Text,
            payload: text.as_bytes().to_vec(),
        };
        self.write_frame(&frame).await
    }

    /// Convenience: send a binary message.
    pub async fn send_bytes(&mut self, data: &[u8]) -> Result<(), WebSocketError> {
        let frame = Frame {
            fin: true,
            opcode: OpCode::Binary,
            payload: data.to_vec(),
        };
        self.write_frame(&frame).await
    }

    /// Convenience: send a `Ping` control frame.
    pub async fn ping(&mut self, payload: &[u8]) -> Result<(), WebSocketError> {
        if payload.len() > MAX_CONTROL_PAYLOAD_BYTES {
            return Err(WebSocketError::Protocol("ping payload too large"));
        }
        let frame = Frame {
            fin: true,
            opcode: OpCode::Ping,
            payload: payload.to_vec(),
        };
        self.write_frame(&frame).await
    }

    /// Initiate a close handshake with an explicit close code and optional reason.
    pub async fn close(
        &mut self,
        close_code: u16,
        reason: Option<&str>,
    ) -> Result<(), WebSocketError> {
        let frame = Frame::close(close_code, reason)?;
        self.write_frame(&frame).await
    }
}

/// Receive progress is connection-owned, including outcomes awaiting a control reply.
#[derive(Debug)]
struct IncomingMessages {
    fragment: Option<(OpCode, Vec<u8>)>,
    ready: Option<Result<Message, WebSocketError>>,
    closed: bool,
    max_frame_size: usize,
    max_message_size: usize,
}

impl Default for IncomingMessages {
    fn default() -> Self {
        Self {
            fragment: None,
            ready: None,
            closed: false,
            max_frame_size: MAX_TEXT_MESSAGE_BYTES,
            max_message_size: MAX_TEXT_MESSAGE_BYTES,
        }
    }
}

impl IncomingMessages {
    fn data_kind(&self, opcode: OpCode) -> Option<OpCode> {
        match opcode {
            OpCode::Text | OpCode::Binary if self.fragment.is_none() => Some(opcode),
            OpCode::Continuation => self.fragment.as_ref().map(|(kind, _)| *kind),
            _ => None,
        }
    }

    fn accept(&mut self, frame: Frame) -> Result<Option<Frame>, WebSocketError> {
        match frame.opcode {
            OpCode::Text | OpCode::Binary => {
                if self.fragment.is_some() {
                    return Err(WebSocketError::Protocol(
                        "new data frame before fragmented message completed",
                    ));
                }
                if frame.payload.len() > self.max_message_size {
                    return Err(WebSocketError::MessageTooLarge {
                        size: frame.payload.len(),
                        limit: self.max_message_size,
                    });
                }
                if frame.fin {
                    self.ready = Some(Ok(message_from_payload(frame.opcode, frame.payload)?));
                } else {
                    self.fragment = Some((frame.opcode, frame.payload));
                }
            }
            OpCode::Continuation => {
                let Some((_, bytes)) = &mut self.fragment else {
                    return Err(WebSocketError::Protocol("unexpected continuation frame"));
                };
                append_message_bytes(bytes, &frame.payload, self.max_message_size)?;
                if frame.fin
                    && let Some((kind, bytes)) = self.fragment.take()
                {
                    self.ready = Some(Ok(message_from_payload(kind, bytes)?));
                }
            }
            OpCode::Ping => {
                return Ok(Some(Frame {
                    fin: true,
                    opcode: OpCode::Pong,
                    payload: frame.payload,
                }));
            }
            OpCode::Pong => {}
            OpCode::Close => {
                let close = close_message(&frame.payload)?;
                self.fragment = None;
                self.closed = true;
                self.ready = Some(Ok(close));
                return Ok(Some(frame));
            }
        }
        Ok(None)
    }

    fn reject(&mut self, error: WebSocketError) {
        self.fragment = None;
        self.closed = true;
        self.ready = Some(Err(error));
    }
}

fn append_message_bytes(
    bytes: &mut Vec<u8>,
    chunk: &[u8],
    limit: usize,
) -> Result<(), WebSocketError> {
    let size = bytes
        .len()
        .checked_add(chunk.len())
        .ok_or(WebSocketError::MessageTooLarge {
            size: usize::MAX,
            limit,
        })?;
    if size > limit {
        return Err(WebSocketError::MessageTooLarge { size, limit });
    }
    bytes.extend_from_slice(chunk);
    Ok(())
}

fn message_from_payload(kind: OpCode, payload: Vec<u8>) -> Result<Message, WebSocketError> {
    match kind {
        OpCode::Text => String::from_utf8(payload)
            .map(Message::Text)
            .map_err(|error| WebSocketError::Utf8(error.utf8_error())),
        OpCode::Binary => Ok(Message::Binary(payload)),
        _ => Err(WebSocketError::Protocol("expected a data message")),
    }
}

fn close_message(payload: &[u8]) -> Result<Message, WebSocketError> {
    if payload.is_empty() {
        return Ok(Message::Close(None, None));
    }
    if payload.len() < 2 {
        return Err(WebSocketError::Protocol("invalid close frame payload"));
    }
    let code = u16::from_be_bytes([payload[0], payload[1]]);
    if !is_valid_close_code(code) {
        return Err(WebSocketError::Protocol("invalid close code"));
    }
    let reason = if payload.len() > 2 {
        Some(std::str::from_utf8(&payload[2..])?.to_owned())
    } else {
        None
    };
    Ok(Message::Close(Some(code), reason))
}

fn receive_error_close_code(error: &WebSocketError) -> Option<u16> {
    match error {
        WebSocketError::Io(_) => None,
        WebSocketError::Protocol(_) => Some(CLOSE_CODE_PROTOCOL_ERROR),
        WebSocketError::Utf8(_) => Some(CLOSE_CODE_INVALID_PAYLOAD),
        WebSocketError::MessageTooLarge { .. } => Some(CLOSE_CODE_MESSAGE_TOO_BIG),
    }
}

/// Buffered frames need the same cancellation checkpoint as a TCP read.
fn receive_checkpoint() -> Result<(), WebSocketError> {
    if asupersync::Cx::with_current(|cx| cx.checkpoint().is_err()).unwrap_or(false) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled").into())
    } else {
        Ok(())
    }
}

/// Retain every byte until a complete frame can be returned, including at a yield.
fn poll_wire_frame<R: AsyncRead + Unpin>(
    stream: &mut R,
    rx: &mut Vec<u8>,
    limits: FrameLimits,
    task: &mut Context<'_>,
) -> Poll<Result<Frame, WebSocketError>> {
    receive_checkpoint()?;
    let mut reads = 0;
    loop {
        if let Some((frame, consumed)) = decode_frame(rx, limits)? {
            rx.drain(..consumed);
            return Poll::Ready(Ok(frame));
        }
        if reads == MAX_IO_OPERATIONS_PER_POLL {
            task.waker().wake_by_ref();
            return Poll::Pending;
        }
        let mut buffer = [0u8; 8192];
        let mut read_buf = ReadBuf::new(&mut buffer);
        ready!(Pin::new(&mut *stream).poll_read(task, &mut read_buf))?;
        if read_buf.filled().is_empty() {
            return Poll::Ready(Err(WebSocketError::Protocol("unexpected EOF")));
        }
        rx.extend_from_slice(read_buf.filled());
        reads += 1;
    }
}

/// Bound work even when control frames and empty fragments are continuously ready.
fn poll_read_message<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    rx: &mut Vec<u8>,
    tx: &mut PendingFrame,
    incoming: &mut IncomingMessages,
    expected: Option<OpCode>,
    task: &mut Context<'_>,
) -> Poll<Result<Message, WebSocketError>> {
    for _ in 0..MAX_FRAMES_PER_POLL {
        receive_checkpoint()?;
        ready!(poll_receive_flush(stream, tx, incoming, task))?;
        let ready_kind = match incoming.ready.as_ref() {
            Some(Ok(Message::Text(_))) => Some(OpCode::Text),
            Some(Ok(Message::Binary(_))) => Some(OpCode::Binary),
            _ => None,
        };
        if let (Some(expected), Some(actual)) = (expected, ready_kind)
            && expected != actual
        {
            // A completed message can survive a cooperative yield or cancellation.
            // A new typed reader must enforce its contract on that retained value.
            fail_receive(
                tx,
                incoming,
                message_type_error(expected),
                Some(CLOSE_CODE_UNSUPPORTED_DATA),
            )?;
        }
        if let Some(message) = ready!(poll_message_ready(stream, tx, incoming, task))? {
            return Poll::Ready(Ok(message));
        }
        let limits = FrameLimits {
            frame: incoming.max_frame_size,
            message: Some((
                incoming
                    .fragment
                    .as_ref()
                    .map_or(0, |(_, bytes)| bytes.len()),
                incoming.max_message_size,
            )),
        };
        let frame = match ready!(poll_wire_frame(stream, rx, limits, task)) {
            Ok(frame) => frame,
            // Cancellation can arrive between ready frames or during a socket
            // read. Preserve the same resumable state as cancellation at entry.
            Err(WebSocketError::Io(error)) if error.kind() == io::ErrorKind::Interrupted => {
                return Poll::Ready(Err(error.into()));
            }
            Err(error) => {
                let code = receive_error_close_code(&error);
                fail_receive(tx, incoming, error, code)?;
                continue;
            }
        };
        if let (Some(expected), Some(actual)) = (expected, incoming.data_kind(frame.opcode))
            && expected != actual
        {
            fail_receive(
                tx,
                incoming,
                message_type_error(expected),
                Some(CLOSE_CODE_UNSUPPORTED_DATA),
            )?;
            continue;
        }
        match incoming.accept(frame) {
            Ok(Some(reply)) => tx.queue(&reply)?,
            Ok(None) => {}
            Err(error) => {
                let code = receive_error_close_code(&error);
                fail_receive(tx, incoming, error, code)?;
            }
        }
    }
    task.waker().wake_by_ref();
    Poll::Pending
}

fn message_type_error(expected: OpCode) -> WebSocketError {
    WebSocketError::Protocol(if expected == OpCode::Text {
        "expected text message, got binary message"
    } else {
        "expected binary message, got text message"
    })
}

fn fail_receive(
    tx: &mut PendingFrame,
    incoming: &mut IncomingMessages,
    error: WebSocketError,
    close_code: Option<u16>,
) -> Result<(), WebSocketError> {
    incoming.reject(error);
    if let Some(code) = close_code {
        tx.queue(&Frame {
            fin: true,
            opcode: OpCode::Close,
            payload: code.to_be_bytes().to_vec(),
        })?;
    }
    Ok(())
}

/// A close or error is delivered only after its queued control frame is flushed.
fn poll_message_ready<W: AsyncWrite + Unpin>(
    stream: &mut W,
    tx: &mut PendingFrame,
    incoming: &mut IncomingMessages,
    task: &mut Context<'_>,
) -> Poll<Result<Option<Message>, WebSocketError>> {
    ready!(poll_receive_flush(stream, tx, incoming, task))?;
    if let Some(message) = incoming.ready.take() {
        Poll::Ready(message.map(Some))
    } else if incoming.closed {
        Poll::Ready(Err(WebSocketError::Protocol("websocket closed")))
    } else {
        Poll::Ready(Ok(None))
    }
}

/// Preserve receive state on interruption, but terminate it after failed output.
fn poll_receive_flush<W: AsyncWrite + Unpin>(
    stream: &mut W,
    tx: &mut PendingFrame,
    incoming: &mut IncomingMessages,
    task: &mut Context<'_>,
) -> Poll<Result<(), WebSocketError>> {
    match tx.poll_flush(stream, task) {
        Poll::Pending => Poll::Pending,
        Poll::Ready(Err(WebSocketError::Io(error)))
            if error.kind() == io::ErrorKind::Interrupted =>
        {
            Poll::Ready(Err(error.into()))
        }
        Poll::Ready(Err(error)) => {
            incoming.fragment = None;
            incoming.closed = true;
            Poll::Ready(Err(match incoming.ready.take() {
                Some(Err(original)) => original,
                _ => error,
            }))
        }
        Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
    }
}

/// The decoder checks declared lengths before retaining or allocating payloads.
#[derive(Clone, Copy)]
struct FrameLimits {
    frame: usize,
    /// Bytes already retained in a fragmented message and its total limit.
    message: Option<(usize, usize)>,
}

impl Default for FrameLimits {
    fn default() -> Self {
        Self {
            frame: MAX_TEXT_MESSAGE_BYTES,
            message: None,
        }
    }
}

impl FrameLimits {
    fn payload_len(self, opcode: OpCode, length: u64) -> Result<usize, WebSocketError> {
        let size = usize::try_from(length).map_err(|_| WebSocketError::MessageTooLarge {
            size: usize::MAX,
            limit: self.frame,
        })?;
        if size > self.frame {
            return Err(WebSocketError::MessageTooLarge {
                size,
                limit: self.frame,
            });
        }
        if !opcode.is_control()
            && let Some((retained, limit)) = self.message
        {
            let retained = if opcode == OpCode::Continuation {
                retained
            } else {
                0
            };
            let total = retained
                .checked_add(size)
                .ok_or(WebSocketError::MessageTooLarge {
                    size: usize::MAX,
                    limit,
                })?;
            if total > limit {
                return Err(WebSocketError::MessageTooLarge { size: total, limit });
            }
        }
        Ok(size)
    }
}

/// Inspect incomplete input without consuming a header or mask ahead of its payload.
fn decode_frame(
    bytes: &[u8],
    limits: FrameLimits,
) -> Result<Option<(Frame, usize)>, WebSocketError> {
    let Some(header) = bytes.get(..2) else {
        return Ok(None);
    };
    let fin = header[0] & 0x80 != 0;
    if header[0] & 0x70 != 0 {
        return Err(WebSocketError::Protocol(
            "reserved bits must be 0 (no extensions negotiated)",
        ));
    }
    let opcode =
        OpCode::from_u8(header[0] & 0x0f).ok_or(WebSocketError::Protocol("invalid opcode"))?;
    if header[1] & 0x80 == 0 {
        return Err(WebSocketError::Protocol(
            "client->server frames must be masked",
        ));
    }
    let length_code = header[1] & 0x7f;
    if opcode.is_control() {
        if !fin {
            return Err(WebSocketError::Protocol(
                "control frames must not be fragmented",
            ));
        }
        if length_code > 125 {
            return Err(WebSocketError::Protocol("control frame too large"));
        }
    }
    let (length, mask_start) = match length_code {
        126 => {
            let Some(length) = bytes.get(2..4) else {
                return Ok(None);
            };
            let length = u64::from(u16::from_be_bytes([length[0], length[1]]));
            if length < 126 {
                return Err(WebSocketError::Protocol("non-minimal payload length"));
            }
            (length, 4)
        }
        127 => {
            let Some(length) = bytes.get(2..10) else {
                return Ok(None);
            };
            let length = u64::from_be_bytes([
                length[0], length[1], length[2], length[3], length[4], length[5], length[6],
                length[7],
            ]);
            if length >> 63 != 0 {
                return Err(WebSocketError::Protocol("invalid 64-bit length"));
            }
            if length <= u64::from(u16::MAX) {
                return Err(WebSocketError::Protocol("non-minimal payload length"));
            }
            (length, 10)
        }
        length => (u64::from(length), 2),
    };
    let payload_len = limits.payload_len(opcode, length)?;
    let payload_start: usize = mask_start + 4;
    let consumed =
        payload_start
            .checked_add(payload_len)
            .ok_or(WebSocketError::MessageTooLarge {
                size: usize::MAX,
                limit: limits.frame,
            })?;
    let Some(payload) = bytes.get(payload_start..consumed) else {
        return Ok(None);
    };
    let mask = &bytes[mask_start..payload_start];
    let payload = payload
        .iter()
        .enumerate()
        .map(|(index, byte)| byte ^ mask[index & 3])
        .collect();
    Ok(Some((
        Frame {
            fin,
            opcode,
            payload,
        },
        consumed,
    )))
}

/// At most one frame is queued. Its bytes and progress survive future cancellation.
#[derive(Debug, Default)]
struct PendingFrame {
    bytes: Vec<u8>,
    offset: usize,
    failed: bool,
    close_queued: bool,
}

impl PendingFrame {
    fn queue(&mut self, frame: &Frame) -> Result<(), WebSocketError> {
        validate_outgoing_frame(frame)?;
        if self.failed {
            return Err(WebSocketError::Protocol("websocket output failed"));
        }
        if !self.bytes.is_empty() {
            return Err(WebSocketError::Protocol("previous frame is still queued"));
        }
        if self.close_queued {
            if frame.opcode == OpCode::Close {
                return Ok(());
            }
            if !frame.opcode.is_control() {
                return Err(WebSocketError::Protocol("cannot send data after close"));
            }
        }
        let len = u64::try_from(frame.payload.len())
            .map_err(|_| WebSocketError::Protocol("len too large"))?;
        self.bytes
            .push((if frame.fin { 0x80 } else { 0 }) | frame.opcode as u8);
        if len <= 125 {
            self.bytes.push(len as u8);
        } else if let Ok(len16) = u16::try_from(len) {
            self.bytes.push(126);
            self.bytes.extend_from_slice(&len16.to_be_bytes());
        } else {
            self.bytes.push(127);
            self.bytes.extend_from_slice(&len.to_be_bytes());
        }
        self.bytes.extend_from_slice(&frame.payload);
        self.offset = 0;
        self.close_queued |= frame.opcode == OpCode::Close;
        Ok(())
    }

    fn poll_flush<W: AsyncWrite + Unpin>(
        &mut self,
        stream: &mut W,
        task: &mut Context<'_>,
    ) -> Poll<Result<(), WebSocketError>> {
        if self.failed {
            return Poll::Ready(Err(WebSocketError::Protocol("websocket output failed")));
        }
        if self.bytes.is_empty() {
            return Poll::Ready(Ok(()));
        }
        let mut writes = 0;
        while self.offset < self.bytes.len() {
            if writes == MAX_IO_OPERATIONS_PER_POLL {
                task.waker().wake_by_ref();
                return Poll::Pending;
            }
            match Pin::new(&mut *stream).poll_write(task, &self.bytes[self.offset..]) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(0)) => {
                    self.failed = true;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "write zero",
                    )
                    .into()));
                }
                Poll::Ready(Err(error)) => {
                    if error.kind() != io::ErrorKind::Interrupted {
                        self.failed = true;
                    }
                    return Poll::Ready(Err(error.into()));
                }
                Poll::Ready(Ok(written)) => self.offset += written,
            }
            writes += 1;
        }
        match Pin::new(stream).poll_flush(task) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => {
                if error.kind() != io::ErrorKind::Interrupted {
                    self.failed = true;
                }
                Poll::Ready(Err(error.into()))
            }
            Poll::Ready(Ok(())) => {
                self.bytes.clear();
                self.offset = 0;
                Poll::Ready(Ok(()))
            }
        }
    }
}

// =============================================================================
// SHA1 (RFC 3174) - minimal implementation
// =============================================================================

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64) * 8;
    let padded_len = (data.len() + 9).div_ceil(64) * 64;
    let mut msg = Vec::with_capacity(padded_len);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut words = [0u32; 80];
        for (word_index, word) in words.iter_mut().take(16).enumerate() {
            let byte_index = word_index * 4;
            *word = u32::from_be_bytes([
                chunk[byte_index],
                chunk[byte_index + 1],
                chunk[byte_index + 2],
                chunk[byte_index + 3],
            ]);
        }
        for i in 16..80 {
            words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
        }

        let mut state_a = h0;
        let mut state_b = h1;
        let mut state_c = h2;
        let mut state_d = h3;
        let mut state_e = h4;

        for (round, &word) in words.iter().enumerate() {
            let (mix, constant) = match round {
                0..=19 => ((state_b & state_c) | ((!state_b) & state_d), 0x5A827999),
                20..=39 => (state_b ^ state_c ^ state_d, 0x6ED9EBA1),
                40..=59 => (
                    (state_b & state_c) | (state_b & state_d) | (state_c & state_d),
                    0x8F1BBCDC,
                ),
                _ => (state_b ^ state_c ^ state_d, 0xCA62C1D6),
            };
            let temp = state_a
                .rotate_left(5)
                .wrapping_add(mix)
                .wrapping_add(state_e)
                .wrapping_add(constant)
                .wrapping_add(word);
            state_e = state_d;
            state_d = state_c;
            state_c = state_b.rotate_left(30);
            state_b = state_a;
            state_a = temp;
        }

        h0 = h0.wrapping_add(state_a);
        h1 = h1.wrapping_add(state_b);
        h2 = h2.wrapping_add(state_c);
        h3 = h3.wrapping_add(state_d);
        h4 = h4.wrapping_add(state_e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

// =============================================================================
// Base64 (RFC 4648) - minimal (no alloc-free tricks; small and deterministic)
// =============================================================================

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let mut idx = 0;
    while idx + 3 <= data.len() {
        let b0 = u32::from(data[idx]);
        let b1 = u32::from(data[idx + 1]);
        let b2 = u32::from(data[idx + 2]);
        let word24 = (b0 << 16) | (b1 << 8) | b2;

        out.push(B64[((word24 >> 18) & 0x3f) as usize] as char);
        out.push(B64[((word24 >> 12) & 0x3f) as usize] as char);
        out.push(B64[((word24 >> 6) & 0x3f) as usize] as char);
        out.push(B64[(word24 & 0x3f) as usize] as char);
        idx += 3;
    }

    let rem = data.len() - idx;
    if rem == 1 {
        let b0 = u32::from(data[idx]);
        let word24 = b0 << 16;
        out.push(B64[((word24 >> 18) & 0x3f) as usize] as char);
        out.push(B64[((word24 >> 12) & 0x3f) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let b0 = u32::from(data[idx]);
        let b1 = u32::from(data[idx + 1]);
        let word24 = (b0 << 16) | (b1 << 8);
        out.push(B64[((word24 >> 18) & 0x3f) as usize] as char);
        out.push(B64[((word24 >> 12) & 0x3f) as usize] as char);
        out.push(B64[((word24 >> 6) & 0x3f) as usize] as char);
        out.push('=');
    }

    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let input = input.trim();
    if !input.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((input.len() / 4) * 3);
    let bytes = input.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        let is_last = idx + 4 == bytes.len();

        let v0 = decode_b64(bytes[idx])?;
        let v1 = decode_b64(bytes[idx + 1])?;
        let b2 = bytes[idx + 2];
        let b3 = bytes[idx + 3];

        let v2 = if b2 == b'=' {
            if !is_last || b3 != b'=' {
                return None;
            }
            64u32
        } else {
            u32::from(decode_b64(b2)?)
        };

        let v3 = if b3 == b'=' {
            if !is_last {
                return None;
            }
            64u32
        } else {
            u32::from(decode_b64(b3)?)
        };

        let word24 = (u32::from(v0) << 18) | (u32::from(v1) << 12) | (v2 << 6) | v3;
        out.push(((word24 >> 16) & 0xff) as u8);
        if b2 != b'=' {
            out.push(((word24 >> 8) & 0xff) as u8);
        }
        if b3 != b'=' {
            out.push((word24 & 0xff) as u8);
        }

        idx += 4;
    }
    Some(out)
}

fn decode_b64(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn is_valid_close_payload(payload: &[u8]) -> bool {
    if payload.is_empty() {
        return true;
    }
    if payload.len() < 2 {
        return false;
    }

    let code = u16::from_be_bytes([payload[0], payload[1]]);
    if !is_valid_close_code(code) {
        return false;
    }

    if payload.len() == 2 {
        return true;
    }

    std::str::from_utf8(&payload[2..]).is_ok()
}

fn build_close_payload(close_code: u16, reason: Option<&str>) -> Result<Vec<u8>, WebSocketError> {
    if !is_valid_close_code(close_code) {
        return Err(WebSocketError::Protocol("invalid close code"));
    }

    let mut payload = Vec::with_capacity(2 + reason.map_or(0, str::len));
    payload.extend_from_slice(&close_code.to_be_bytes());
    if let Some(reason_str) = reason {
        let mut end = reason_str.len().min(MAX_CLOSE_REASON_BYTES);
        while end > 0 && !reason_str.is_char_boundary(end) {
            end -= 1;
        }
        payload.extend_from_slice(&reason_str.as_bytes()[..end]);
    }
    Ok(payload)
}

fn is_valid_close_code(code: u16) -> bool {
    matches!(
        code,
        1000 | 1001 | 1002 | 1003 | 1007 | 1008 | 1009 | 1010 | 1011 | 1012 | 1013 | 1014 | 3000
            ..=4999
    )
}

fn validate_outgoing_frame(frame: &Frame) -> Result<(), WebSocketError> {
    if frame.opcode.is_control() {
        if !frame.fin {
            return Err(WebSocketError::Protocol(
                "control frames must not be fragmented",
            ));
        }
        if frame.payload.len() > MAX_CONTROL_PAYLOAD_BYTES {
            return Err(WebSocketError::Protocol("control frame too large"));
        }
        if matches!(frame.opcode, OpCode::Close) && !is_valid_close_payload(&frame.payload) {
            return Err(WebSocketError::Protocol("invalid close frame payload"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::io::Read;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Wake, Waker};
    use std::time::Duration;

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn poll_once<F: Future>(future: F, task: &mut Context<'_>) -> Poll<F::Output> {
        std::pin::pin!(future).as_mut().poll(task)
    }

    fn masked_frame(fin: bool, opcode: OpCode, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 125);
        let mut bytes = vec![(if fin { 0x80 } else { 0 }) | opcode as u8];
        bytes.push(0x80 | u8::try_from(payload.len()).unwrap());
        bytes.extend_from_slice(&[1, 2, 3, 4]);
        bytes.extend(
            payload
                .iter()
                .enumerate()
                .map(|(i, b)| b ^ [1, 2, 3, 4][i & 3]),
        );
        bytes
    }

    fn buffered_websocket(buffered: Vec<u8>) -> (WebSocket, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (server, _) = listener.accept().unwrap();
        let server = TcpStream::try_from(server).unwrap();
        (WebSocket::new(server, buffered), client)
    }

    fn resume_message(ws: &mut WebSocket, task: &mut Context<'_>) -> Message {
        for _ in 0..16 {
            // Drop and recreate the receive future at each cooperative yield.
            if let Poll::Ready(result) = poll_once(ws.read_message(), task) {
                return result.unwrap();
            }
        }
        panic!("buffered message did not finish within the bounded poll count");
    }

    #[test]
    fn subprotocol_offer_and_response_fields_preserve_exactly_one_negotiation() {
        let offers = OfferedSubprotocols::parse([&b"a, b"[..], &b"\tc.v2 "[..]].into_iter()).unwrap();
        assert_eq!(offers.preferred(&["b".into(), "a".into()]).as_deref(), Some("b"));
        assert_eq!(offers.preferred(&["C.v2".into()]), None);
        for value in [&b""[..], b"a,", b"a, a", b"a/b", b"a\rb", b"\xff"] {
            assert!(OfferedSubprotocols::parse([value].into_iter()).is_none());
        }
        assert_eq!(offers.selection(std::iter::empty(), None), Ok(None));
        assert!(offers.selection(std::iter::empty(), Some("a")).is_err());
        assert!(offers.selection([&b"a"[..], b"b"].into_iter(), None).is_err());
        assert!(offers.selection([&b"a,b"[..]].into_iter(), None).is_err());
        assert!(
            offers
                .selection([&b"a"[..]].into_iter(), Some("b"))
                .is_err()
        );
        assert_eq!(
            offers.selection([&b" b\t"[..]].into_iter(), Some("b")),
            Ok(Some("b".into()))
        );
    }

    #[derive(Default)]
    struct ShortWriter {
        bytes: Vec<u8>,
        credit: usize,
        max_write: Option<usize>,
        flush_blocked: bool,
        failure: Option<io::ErrorKind>,
        flush_failure: Option<io::ErrorKind>,
        cancel_on_failure: Option<asupersync::Cx>,
        write_zero: bool,
    }

    impl AsyncRead for ShortWriter {
        fn poll_read(
            self: Pin<&mut Self>,
            _task: &mut Context<'_>,
            _buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            panic!("scripted writer has no unbuffered input");
        }
    }

    impl AsyncWrite for ShortWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _task: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let writer = self.get_mut();
            if let Some(kind) = writer.failure {
                if let Some(cx) = writer.cancel_on_failure.take() {
                    cx.cancel_fast(asupersync::types::CancelKind::User);
                }
                return Poll::Ready(Err(io::Error::new(kind, "scripted write failure")));
            }
            if writer.write_zero {
                return Poll::Ready(Ok(0));
            }
            let count = writer
                .credit
                .min(bytes.len())
                .min(writer.max_write.unwrap_or(usize::MAX));
            if count == 0 {
                return Poll::Pending;
            }
            writer.bytes.extend_from_slice(&bytes[..count]);
            writer.credit -= count;
            Poll::Ready(Ok(count))
        }

        fn poll_flush(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<io::Result<()>> {
            let writer = self.get_mut();
            if let Some(kind) = writer.flush_failure {
                if let Some(cx) = writer.cancel_on_failure.take() {
                    cx.cancel_fast(asupersync::types::CancelKind::User);
                }
                Poll::Ready(Err(io::Error::new(kind, "scripted flush failure")))
            } else if writer.flush_blocked {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll_flush(task)
        }
    }

    struct ReadyReader {
        bytes: Vec<u8>,
        offset: usize,
        chunk_size: usize,
        cancel_after_read: Option<asupersync::Cx>,
        written: Vec<u8>,
    }

    impl AsyncRead for ReadyReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _task: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let reader = self.get_mut();
            let count = (reader.bytes.len() - reader.offset)
                .min(buffer.remaining())
                .min(reader.chunk_size);
            if count > 0 {
                buffer.put_slice(&reader.bytes[reader.offset..reader.offset + count]);
                reader.offset += count;
                if let Some(cx) = reader.cancel_after_read.take() {
                    cx.cancel_fast(asupersync::types::CancelKind::User);
                }
            }
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for ReadyReader {
        fn poll_write(
            self: Pin<&mut Self>,
            _task: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.get_mut().written.extend_from_slice(bytes);
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn generic_transport_preserves_raw_frame_and_message_mode_boundaries() {
        let input = ReadyReader {
            bytes: masked_frame(true, OpCode::Binary, b"four"),
            offset: 0,
            chunk_size: usize::MAX,
            cancel_after_read: None,
            written: Vec::new(),
        };
        let mut socket = WebSocket::with_receive_limits(input, Vec::new(), 8, 3);
        let mut task = Context::from_waker(Waker::noop());
        let raw = poll_once(socket.read_frame(), &mut task);
        assert!(
            matches!(raw, Poll::Ready(Ok(Frame { opcode: OpCode::Binary, ref payload, .. })) if payload == b"four")
        );

        let mut input = masked_frame(false, OpCode::Text, b"a");
        input.extend(masked_frame(true, OpCode::Pong, b"").repeat(MAX_FRAMES_PER_POLL - 1));
        input.extend(masked_frame(true, OpCode::Continuation, b"bc"));
        socket.stream.bytes.extend_from_slice(&input);
        assert!(poll_once(socket.read_message(), &mut task).is_pending());
        assert!(matches!(
            poll_once(socket.read_frame(), &mut task),
            Poll::Ready(Err(WebSocketError::Protocol(
                "message reader has pending or closed state"
            )))
        ));
        assert!(
            matches!(poll_once(socket.read_message(), &mut task), Poll::Ready(Ok(Message::Text(ref text))) if text == "abc")
        );
    }

    #[test]
    fn aggregate_limit_arithmetic_rejects_overflow_before_any_payload() {
        let limits = FrameLimits {
            frame: usize::MAX,
            message: Some((usize::MAX, usize::MAX)),
        };
        assert!(matches!(
            decode_frame(&[0x80, 0x81], limits),
            Err(WebSocketError::MessageTooLarge {
                size: usize::MAX,
                limit: usize::MAX
            })
        ));
        // A control frame carries no application bytes and cannot overflow that total.
        assert!(decode_frame(&[0x89, 0x81], limits).unwrap().is_none());
        let initial = FrameLimits {
            frame: 8,
            message: Some((usize::MAX, 3)),
        };
        assert!(matches!(
            decode_frame(&[0x81, 0x84], initial),
            Err(WebSocketError::MessageTooLarge { size: 4, limit: 3 })
        ));
    }

    #[test]
    fn buffered_pongs_yield_and_resume_without_losing_messages() {
        let mut buffered = masked_frame(true, OpCode::Pong, b"").repeat(MAX_FRAMES_PER_POLL * 3);
        buffered.extend(masked_frame(true, OpCode::Text, b"ready"));
        let next = masked_frame(true, OpCode::Binary, &[0, 0xff]);
        buffered.extend_from_slice(&next);
        let (mut ws, _client) = buffered_websocket(buffered);
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);

        assert!(poll_once(ws.read_message(), &mut task).is_pending());
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(
            ws.rx.len() > next.len(),
            "the frame burst must not drain in one poll"
        );
        assert_eq!(
            resume_message(&mut ws, &mut task),
            Message::Text("ready".into())
        );
        assert_eq!(
            ws.rx, next,
            "the next application message must remain unread"
        );
        assert_eq!(
            resume_message(&mut ws, &mut task),
            Message::Binary(vec![0, 0xff])
        );
        assert!(ws.rx.is_empty());
    }

    #[test]
    fn typed_reader_rejects_opposite_message_retained_at_frame_budget() {
        for opcode in [OpCode::Text, OpCode::Binary] {
            let mut buffered =
                masked_frame(true, OpCode::Pong, b"").repeat(MAX_FRAMES_PER_POLL - 1);
            buffered.extend(masked_frame(true, opcode, b"ready"));
            let (mut ws, mut client) = buffered_websocket(buffered);
            let mut task = Context::from_waker(Waker::noop());
            assert!(poll_once(ws.read_message(), &mut task).is_pending());
            assert!(ws.rx.is_empty());
            assert!(
                ws.incoming.ready.is_some(),
                "last frame completed before the yield"
            );
            // A cancelled outgoing write may also leave a queued frame between
            // the two receive futures. It must finish before the rejection close.
            ws.tx
                .queue(&Frame {
                    fin: true,
                    opcode: OpCode::Pong,
                    payload: b"queued".to_vec(),
                })
                .unwrap();

            let result = if opcode == OpCode::Binary {
                poll_once(ws.read_text(), &mut task).map_ok(|_| ())
            } else {
                poll_once(ws.read_bytes(), &mut task).map_ok(|_| ())
            };
            assert!(matches!(
                result,
                Poll::Ready(Err(WebSocketError::Protocol(_)))
            ));
            let mut output = [0u8; 12];
            client.read_exact(&mut output).unwrap();
            assert_eq!(
                output, *b"\x8a\x06queued\x88\x02\x03\xeb",
                "typed rejection must finish pending output then send close 1003"
            );
            assert!(ws.incoming.closed);
            assert!(ws.incoming.ready.is_none());
            assert!(matches!(
                poll_once(ws.read_message(), &mut task),
                Poll::Ready(Err(WebSocketError::Protocol("websocket closed")))
            ));
        }
    }

    #[test]
    fn empty_continuations_yield_and_preserve_messages_pongs_and_close() {
        for binary in [false, true] {
            let payload = if binary {
                vec![0, 0xff, 0x80, 1]
            } else {
                "💾".as_bytes().to_vec()
            };
            let opcode = if binary { OpCode::Binary } else { OpCode::Text };
            let mut buffered = masked_frame(false, opcode, &payload[..2]);
            let mut expected_pongs = Vec::new();
            for _ in 0..MAX_FRAMES_PER_POLL * 3 {
                buffered.extend(masked_frame(false, OpCode::Continuation, b""));
                buffered.extend(masked_frame(true, OpCode::Ping, b"alive"));
                expected_pongs.extend_from_slice(b"\x8a\x05alive");
            }
            buffered.extend(masked_frame(true, OpCode::Continuation, &payload[2..]));
            buffered.extend(masked_frame(true, OpCode::Close, &1000_u16.to_be_bytes()));
            let (mut ws, mut client) = buffered_websocket(buffered);
            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut task = Context::from_waker(&waker);

            assert!(poll_once(ws.read_message(), &mut task).is_pending());
            assert!(wakes.0.load(Ordering::SeqCst) > 0);
            assert_eq!(ws.incoming.fragment.as_ref().unwrap().1, payload[..2]);
            let expected = if binary {
                Message::Binary(payload)
            } else {
                Message::Text(String::from_utf8(payload).unwrap())
            };
            assert_eq!(resume_message(&mut ws, &mut task), expected);
            assert_eq!(
                resume_message(&mut ws, &mut task),
                Message::Close(Some(1000), None)
            );
            expected_pongs.extend_from_slice(b"\x88\x02\x03\xe8");
            let mut actual = vec![0; expected_pongs.len()];
            client.read_exact(&mut actual).unwrap();
            assert_eq!(
                actual, expected_pongs,
                "control replies must not be lost or replayed"
            );
            assert!(matches!(
                poll_once(ws.read_message(), &mut task),
                Poll::Ready(Err(WebSocketError::Protocol("websocket closed")))
            ));
        }
    }

    #[test]
    fn buffered_reads_observe_cancellation_before_consuming_input() {
        let buffered = masked_frame(true, OpCode::Text, b"retained");
        let (mut ws, _client) = buffered_websocket(buffered.clone());
        let cx = asupersync::Cx::for_testing();
        cx.cancel_fast(asupersync::types::CancelKind::User);
        let mut task = Context::from_waker(Waker::noop());
        {
            let _current = asupersync::Cx::set_current(Some(cx));
            for result in [
                poll_once(ws.read_frame(), &mut task).map_ok(|_| ()),
                poll_once(ws.read_message(), &mut task).map_ok(|_| ()),
            ] {
                assert!(matches!(result, Poll::Ready(Err(WebSocketError::Io(error)))
                    if error.kind() == io::ErrorKind::Interrupted));
            }
            assert_eq!(ws.rx, buffered);
        }
        assert_eq!(
            resume_message(&mut ws, &mut task),
            Message::Text("retained".into())
        );
    }

    #[test]
    fn cancellation_after_cooperative_yield_keeps_fragment_progress() {
        let mut buffered = masked_frame(false, OpCode::Text, b"before ");
        buffered
            .extend(masked_frame(false, OpCode::Continuation, b"").repeat(MAX_FRAMES_PER_POLL * 2));
        buffered.extend(masked_frame(true, OpCode::Continuation, b"after"));
        let (mut ws, _client) = buffered_websocket(buffered);
        let cx = asupersync::Cx::for_testing();
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);
        {
            let _current = asupersync::Cx::set_current(Some(cx.clone()));
            assert!(poll_once(ws.read_text(), &mut task).is_pending());
            assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
            let remaining = ws.rx.clone();
            cx.cancel_fast(asupersync::types::CancelKind::User);
            assert!(matches!(poll_once(ws.read_message(), &mut task),
                Poll::Ready(Err(WebSocketError::Io(error)))
                if error.kind() == io::ErrorKind::Interrupted));
            assert_eq!(ws.rx, remaining);
            assert_eq!(ws.incoming.fragment.as_ref().unwrap().1, b"before ");
        }
        assert_eq!(
            resume_message(&mut ws, &mut task),
            Message::Text("before after".into())
        );
    }

    #[test]
    fn cancellation_between_ready_frames_keeps_fragment_progress() {
        for opcode in [OpCode::Ping, OpCode::Pong] {
            let cx = asupersync::Cx::for_testing();
            let remaining = masked_frame(true, OpCode::Continuation, b"after");
            let mut input = ReadyReader {
                bytes: [masked_frame(true, opcode, b"alive"), remaining.clone()].concat(),
                offset: 0,
                chunk_size: usize::MAX,
                cancel_after_read: Some(cx.clone()),
                written: Vec::new(),
            };
            let mut rx = masked_frame(false, OpCode::Text, b"before ");
            let mut tx = PendingFrame::default();
            let mut incoming = IncomingMessages::default();
            let mut task = Context::from_waker(Waker::noop());
            {
                let _current = asupersync::Cx::set_current(Some(cx));
                assert!(matches!(
                    poll_read_message(&mut input, &mut rx, &mut tx, &mut incoming, None, &mut task),
                    Poll::Ready(Err(WebSocketError::Io(error)))
                        if error.kind() == io::ErrorKind::Interrupted
                ));
                assert!(!incoming.closed);
                assert_eq!(incoming.fragment.as_ref().unwrap().1, b"before ");
                assert_eq!(rx, remaining);
                assert!(
                    input.written.is_empty(),
                    "cancelled reads must retain queued replies"
                );
            }
            assert!(matches!(
                poll_read_message(&mut input, &mut rx, &mut tx, &mut incoming, None, &mut task),
                Poll::Ready(Ok(Message::Text(text))) if text == "before after"
            ));
            assert_eq!(
                input.written,
                if opcode == OpCode::Ping {
                    &b"\x8a\x05alive"[..]
                } else {
                    &[]
                }
            );
        }
    }

    #[test]
    fn interrupted_control_writes_and_flushes_preserve_receive_progress() {
        #[derive(Clone, Copy)]
        enum PendingOutcome {
            Pong,
            Close,
            ProtocolError,
        }

        for outcome in [
            PendingOutcome::Pong,
            PendingOutcome::Close,
            PendingOutcome::ProtocolError,
        ] {
            for interrupt_flush in [false, true] {
                let mut incoming = IncomingMessages::default();
                let mut tx = PendingFrame::default();
                let mut rx = Vec::new();
                let expected = match outcome {
                    PendingOutcome::Pong => {
                        incoming
                            .accept(Frame {
                                fin: false,
                                opcode: OpCode::Text,
                                payload: b"before ".to_vec(),
                            })
                            .unwrap();
                        let reply = incoming
                            .accept(Frame {
                                fin: true,
                                opcode: OpCode::Ping,
                                payload: b"alive".to_vec(),
                            })
                            .unwrap()
                            .unwrap();
                        tx.queue(&reply).unwrap();
                        rx = masked_frame(true, OpCode::Continuation, b"after");
                        b"\x8a\x05alive".to_vec()
                    }
                    PendingOutcome::Close => {
                        let reply = incoming
                            .accept(Frame {
                                fin: true,
                                opcode: OpCode::Close,
                                payload: b"\x03\xe8done".to_vec(),
                            })
                            .unwrap()
                            .unwrap();
                        tx.queue(&reply).unwrap();
                        b"\x88\x06\x03\xe8done".to_vec()
                    }
                    PendingOutcome::ProtocolError => {
                        fail_receive(
                            &mut tx,
                            &mut incoming,
                            WebSocketError::Protocol("original protocol failure"),
                            Some(CLOSE_CODE_PROTOCOL_ERROR),
                        )
                        .unwrap();
                        b"\x88\x02\x03\xea".to_vec()
                    }
                };
                let remaining = rx.clone();
                let mut output = ShortWriter {
                    credit: if interrupt_flush { usize::MAX } else { 3 },
                    flush_blocked: interrupt_flush,
                    ..ShortWriter::default()
                };
                let cx = asupersync::Cx::for_testing();
                let mut task = Context::from_waker(Waker::noop());
                {
                    let _current = asupersync::Cx::set_current(Some(cx.clone()));
                    assert!(
                        poll_once(
                            poll_fn(|task| {
                                poll_read_message(
                                    &mut output,
                                    &mut rx,
                                    &mut tx,
                                    &mut incoming,
                                    None,
                                    task,
                                )
                            }),
                            &mut task
                        )
                        .is_pending()
                    );
                    let offset = tx.offset;
                    assert_eq!(offset, if interrupt_flush { expected.len() } else { 3 });
                    assert_eq!(output.bytes, expected[..offset]);
                    output.cancel_on_failure = Some(cx.clone());
                    if interrupt_flush {
                        output.flush_failure = Some(io::ErrorKind::Interrupted);
                    } else {
                        output.failure = Some(io::ErrorKind::Interrupted);
                    }
                    assert!(matches!(
                        poll_once(poll_fn(|task| {
                            poll_read_message(&mut output, &mut rx, &mut tx, &mut incoming, None, task)
                        }), &mut task),
                        Poll::Ready(Err(WebSocketError::Io(error)))
                            if error.kind() == io::ErrorKind::Interrupted
                    ));
                    assert!(
                        cx.checkpoint().is_err(),
                        "cancellation arrived inside the I/O poll"
                    );
                    assert!(!tx.failed);
                    assert_eq!(tx.offset, offset);
                    assert_eq!(output.bytes, expected[..offset]);
                    assert_eq!(rx, remaining);
                    assert_eq!(incoming.closed, !matches!(outcome, PendingOutcome::Pong));
                    assert_eq!(
                        incoming.fragment.is_some(),
                        matches!(outcome, PendingOutcome::Pong)
                    );
                    assert_eq!(
                        incoming.ready.is_some(),
                        !matches!(outcome, PendingOutcome::Pong)
                    );
                }

                output.failure = None;
                output.flush_failure = None;
                output.flush_blocked = false;
                output.credit = usize::MAX;
                let result = poll_read_message(
                    &mut output,
                    &mut rx,
                    &mut tx,
                    &mut incoming,
                    None,
                    &mut task,
                );
                match outcome {
                    PendingOutcome::Pong => assert!(matches!(result,
                        Poll::Ready(Ok(Message::Text(text))) if text == "before after")),
                    PendingOutcome::Close => assert!(matches!(result,
                        Poll::Ready(Ok(Message::Close(Some(1000), Some(reason)))) if reason == "done")),
                    PendingOutcome::ProtocolError => assert!(matches!(
                        result,
                        Poll::Ready(Err(WebSocketError::Protocol("original protocol failure")))
                    )),
                }
                assert_eq!(output.bytes, expected);
                assert!(tx.bytes.is_empty());
                assert!(matches!(
                    tx.poll_flush(&mut output, &mut task),
                    Poll::Ready(Ok(()))
                ));
                assert_eq!(
                    output.bytes, expected,
                    "resuming must not replay control bytes"
                );
            }
        }
    }

    #[test]
    fn continuously_ready_short_reads_yield_without_losing_frame_bytes() {
        let payload = vec![0x5a; MAX_IO_OPERATIONS_PER_POLL * 3];
        let wire = masked_frame(true, OpCode::Binary, &payload);
        let next = masked_frame(true, OpCode::Text, b"next");
        let mut input = ReadyReader {
            bytes: [wire.as_slice(), &next].concat(),
            offset: 0,
            chunk_size: 1,
            cancel_after_read: None,
            written: Vec::new(),
        };
        let mut rx = Vec::new();
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);

        assert!(
            poll_once(
                poll_fn(|task| poll_wire_frame(&mut input, &mut rx, FrameLimits::default(), task)),
                &mut task
            )
            .is_pending()
        );
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(input.offset > 0 && input.offset < wire.len());
        assert_eq!(rx, wire[..input.offset]);
        let mut received = None;
        for _ in 0..8 {
            if let Poll::Ready(result) = poll_once(
                poll_fn(|task| poll_wire_frame(&mut input, &mut rx, FrameLimits::default(), task)),
                &mut task,
            ) {
                received = Some(result.unwrap());
                break;
            }
        }
        assert_eq!(
            received,
            Some(Frame {
                fin: true,
                opcode: OpCode::Binary,
                payload
            })
        );
        assert_eq!(input.offset, wire.len());
        assert!(rx.is_empty());
        assert!(matches!(
            poll_wire_frame(&mut input, &mut rx, FrameLimits::default(), &mut task),
            Poll::Ready(Ok(frame)) if frame.payload == b"next"
        ));
    }

    #[test]
    fn continuously_ready_short_writes_yield_without_replaying_frame_bytes() {
        let payload = vec![0x5a; MAX_IO_OPERATIONS_PER_POLL * 3];
        let mut expected = vec![0x82, u8::try_from(payload.len()).unwrap()];
        expected.extend_from_slice(&payload);
        let mut tx = PendingFrame::default();
        tx.queue(&Frame {
            fin: true,
            opcode: OpCode::Binary,
            payload,
        })
        .unwrap();
        let mut output = ShortWriter {
            credit: usize::MAX,
            max_write: Some(1),
            ..ShortWriter::default()
        };
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);

        assert!(
            poll_once(poll_fn(|task| tx.poll_flush(&mut output, task)), &mut task).is_pending()
        );
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(tx.offset > 0 && tx.offset < expected.len());
        assert_eq!(output.bytes, expected[..tx.offset]);
        for _ in 0..8 {
            if let Poll::Ready(result) =
                poll_once(poll_fn(|task| tx.poll_flush(&mut output, task)), &mut task)
            {
                result.unwrap();
                break;
            }
        }
        assert!(tx.bytes.is_empty());
        assert_eq!(output.bytes, expected);
        assert!(matches!(
            tx.poll_flush(&mut output, &mut task),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(
            output.bytes, expected,
            "a resumed flush must not send the frame twice"
        );
    }

    #[test]
    fn frame_decoder_keeps_incomplete_headers_masks_and_payloads() {
        // RFC masking with key 01 02 03 04: "hello" becomes "igohn".
        const FIRST: &[u8] = b"\x81\x85\x01\x02\x03\x04igohn";
        const NEXT: &[u8] = b"\x89\x80\x01\x02\x03\x04";
        for split in 0..FIRST.len() {
            assert!(
                decode_frame(&FIRST[..split], FrameLimits::default())
                    .unwrap()
                    .is_none()
            );
        }
        let received = [FIRST, NEXT].concat();
        let (frame, consumed) = decode_frame(&received, FrameLimits::default())
            .unwrap()
            .unwrap();
        assert_eq!(
            frame,
            Frame {
                fin: true,
                opcode: OpCode::Text,
                payload: b"hello".to_vec()
            }
        );
        assert_eq!(consumed, FIRST.len());
        let (next, consumed) = decode_frame(&received[consumed..], FrameLimits::default())
            .unwrap()
            .unwrap();
        assert_eq!(
            next,
            Frame {
                fin: true,
                opcode: OpCode::Ping,
                payload: Vec::new()
            }
        );
        assert_eq!(consumed, NEXT.len());
    }

    #[test]
    fn frame_decoder_checks_extended_lengths_before_waiting_for_payload() {
        for prefix in [
            vec![0x82, 0xfe, 0, 125],
            vec![0x82, 0xff, 0, 0, 0, 0, 0, 0, 0xff, 0xff],
            vec![0x82, 0xff, 0x80, 0, 0, 0, 0, 0, 0, 0],
            vec![0x89, 0xfe],
        ] {
            assert!(matches!(
                decode_frame(&prefix, FrameLimits::default()),
                Err(WebSocketError::Protocol(_))
            ));
        }
        let mut oversized = vec![0x82, 0xff];
        oversized.extend_from_slice(&(MAX_TEXT_MESSAGE_BYTES as u64 + 1).to_be_bytes());
        assert!(matches!(
            decode_frame(&oversized, FrameLimits::default()),
            Err(WebSocketError::MessageTooLarge { .. })
        ));

        for (length, header) in [
            (126_usize, vec![0x82, 0xfe, 0, 126]),
            (65536_usize, vec![0x82, 0xff, 0, 0, 0, 0, 0, 1, 0, 0]),
        ] {
            let mut wire = header;
            wire.extend_from_slice(&[1, 2, 3, 4]);
            let payload = vec![0x5a; length];
            wire.extend(
                payload
                    .iter()
                    .enumerate()
                    .map(|(i, b)| b ^ [1, 2, 3, 4][i & 3]),
            );
            for split in [2, 3, 4, 5, 7, 9, wire.len() - 1] {
                assert!(
                    decode_frame(&wire[..split], FrameLimits::default())
                        .unwrap()
                        .is_none()
                );
            }
            let (frame, consumed) = decode_frame(&wire, FrameLimits::default())
                .unwrap()
                .unwrap();
            assert_eq!(frame.payload, payload);
            assert_eq!(frame.opcode, OpCode::Binary);
            assert_eq!(consumed, wire.len());
        }
    }

    #[test]
    fn queued_frame_survives_cancelled_short_writes_at_every_byte_boundary() {
        let frame = Frame {
            fin: true,
            opcode: OpCode::Binary,
            payload: vec![0x5a; 130],
        };
        let mut expected = vec![0x82, 126, 0, 130];
        expected.extend_from_slice(&frame.payload);
        let next = Frame {
            fin: true,
            opcode: OpCode::Text,
            payload: b"next".to_vec(),
        };
        for split in 0..expected.len() {
            let mut queued = PendingFrame::default();
            queued.queue(&frame).unwrap();
            let mut output = ShortWriter {
                credit: split,
                ..ShortWriter::default()
            };
            let mut task = Context::from_waker(Waker::noop());
            {
                let mut flush = Box::pin(poll_fn(|task| queued.poll_flush(&mut output, task)));
                assert!(flush.as_mut().poll(&mut task).is_pending());
            }
            assert_eq!(output.bytes, expected[..split]);
            assert_eq!(queued.offset, split);
            assert!(
                queued.queue(&next).is_err(),
                "a pending frame cannot be replaced"
            );

            output.credit = usize::MAX;
            assert!(matches!(
                queued.poll_flush(&mut output, &mut task),
                Poll::Ready(Ok(()))
            ));
            assert_eq!(output.bytes, expected);
            queued.queue(&next).unwrap();
            assert!(matches!(
                queued.poll_flush(&mut output, &mut task),
                Poll::Ready(Ok(()))
            ));
            assert_eq!(
                output.bytes,
                [expected.as_slice(), b"\x81\x04next"].concat()
            );
        }
    }

    #[test]
    fn queued_frame_survives_cancelled_flush_without_replaying_bytes() {
        let frame = Frame {
            fin: true,
            opcode: OpCode::Text,
            payload: b"once".to_vec(),
        };
        let mut queued = PendingFrame::default();
        queued.queue(&frame).unwrap();
        let mut output = ShortWriter {
            credit: usize::MAX,
            flush_blocked: true,
            ..ShortWriter::default()
        };
        let mut task = Context::from_waker(Waker::noop());
        {
            let mut flush = Box::pin(poll_fn(|task| queued.poll_flush(&mut output, task)));
            assert!(flush.as_mut().poll(&mut task).is_pending());
        }
        assert_eq!(output.bytes, b"\x81\x04once");
        output.flush_blocked = false;
        assert!(matches!(
            queued.poll_flush(&mut output, &mut task),
            Poll::Ready(Ok(()))
        ));
        assert!(matches!(
            queued.poll_flush(&mut output, &mut task),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(output.bytes, b"\x81\x04once");
    }

    #[test]
    fn failed_frame_write_cannot_be_followed_by_another_frame() {
        for zero in [false, true] {
            let frame = Frame {
                fin: true,
                opcode: OpCode::Text,
                payload: b"unfinished".to_vec(),
            };
            let mut queued = PendingFrame::default();
            queued.queue(&frame).unwrap();
            let mut output = ShortWriter {
                credit: 3,
                ..ShortWriter::default()
            };
            let mut task = Context::from_waker(Waker::noop());
            assert!(queued.poll_flush(&mut output, &mut task).is_pending());
            output.write_zero = zero;
            output.failure = (!zero).then_some(io::ErrorKind::BrokenPipe);
            assert!(matches!(
                queued.poll_flush(&mut output, &mut task),
                Poll::Ready(Err(WebSocketError::Io(_)))
            ));
            output.write_zero = false;
            output.failure = None;
            output.credit = usize::MAX;
            assert!(matches!(
                queued.poll_flush(&mut output, &mut task),
                Poll::Ready(Err(_))
            ));
            assert!(queued.queue(&frame).is_err());
            assert_eq!(output.bytes, b"\x81\x0au");
        }
    }

    #[test]
    fn message_reader_reassembles_text_and_binary_around_control_frames() {
        for (kind, payload) in [
            (OpCode::Text, "💾".as_bytes().to_vec()),
            (OpCode::Binary, vec![0, 0xff, 0x80, 1]),
        ] {
            let mut incoming = IncomingMessages::default();
            assert!(
                incoming
                    .accept(Frame {
                        fin: false,
                        opcode: kind,
                        payload: payload[..2].to_vec(),
                    })
                    .unwrap()
                    .is_none()
            );
            let reply = incoming
                .accept(Frame {
                    fin: true,
                    opcode: OpCode::Ping,
                    payload: b"alive".to_vec(),
                })
                .unwrap()
                .unwrap();
            assert_eq!(
                reply,
                Frame {
                    fin: true,
                    opcode: OpCode::Pong,
                    payload: b"alive".to_vec()
                }
            );
            incoming
                .accept(Frame {
                    fin: true,
                    opcode: OpCode::Pong,
                    payload: Vec::new(),
                })
                .unwrap();
            incoming
                .accept(Frame {
                    fin: false,
                    opcode: OpCode::Continuation,
                    payload: payload[2..3].to_vec(),
                })
                .unwrap();
            assert!(incoming.ready.is_none());
            incoming
                .accept(Frame {
                    fin: true,
                    opcode: OpCode::Continuation,
                    payload: payload[3..].to_vec(),
                })
                .unwrap();
            let expected = if kind == OpCode::Text {
                Message::Text("💾".to_owned())
            } else {
                Message::Binary(payload)
            };
            assert_eq!(incoming.ready.take().unwrap().unwrap(), expected);
            assert!(incoming.fragment.is_none());
        }
    }

    #[test]
    fn message_reader_rejects_invalid_fragment_sequences_and_utf8() {
        let mut incoming = IncomingMessages::default();
        assert!(matches!(
            incoming.accept(Frame {
                fin: true,
                opcode: OpCode::Continuation,
                payload: Vec::new(),
            }),
            Err(WebSocketError::Protocol(_))
        ));
        incoming
            .accept(Frame {
                fin: false,
                opcode: OpCode::Text,
                payload: b"start".to_vec(),
            })
            .unwrap();
        assert!(matches!(
            incoming.accept(Frame {
                fin: true,
                opcode: OpCode::Binary,
                payload: b"interleaved".to_vec(),
            }),
            Err(WebSocketError::Protocol(_))
        ));

        let mut incoming = IncomingMessages::default();
        let error = incoming
            .accept(Frame {
                fin: true,
                opcode: OpCode::Text,
                payload: vec![0xff],
            })
            .unwrap_err();
        assert!(matches!(error, WebSocketError::Utf8(_)));
        assert_eq!(receive_error_close_code(&error), Some(1007));
        let error = close_message(&[0x03, 0xe8, 0xff]).unwrap_err();
        assert!(matches!(error, WebSocketError::Utf8(_)));
        assert_eq!(receive_error_close_code(&error), Some(1007));
        for invalid in [&[0x03][..], &[0x03, 0xee][..]] {
            let error = close_message(invalid).unwrap_err();
            assert_eq!(receive_error_close_code(&error), Some(1002));
        }
        assert_eq!(close_message(&[]).unwrap(), Message::Close(None, None));
    }

    #[test]
    fn message_size_limit_rejects_before_extending_fragments() {
        let mut bytes = vec![1, 2, 3];
        append_message_bytes(&mut bytes, &[4, 5], 5).unwrap();
        append_message_bytes(&mut bytes, &[], 5).unwrap();
        let error = append_message_bytes(&mut bytes, &[6], 5).unwrap_err();
        assert!(matches!(
            error,
            WebSocketError::MessageTooLarge { size: 6, limit: 5 }
        ));
        assert_eq!(receive_error_close_code(&error), Some(1009));
        assert_eq!(bytes, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn close_result_survives_cancelled_control_writes_and_flush() {
        let close = Frame {
            fin: true,
            opcode: OpCode::Close,
            payload: b"\x03\xe8done".to_vec(),
        };
        let expected = b"\x88\x06\x03\xe8done";
        for split in 0..=expected.len() {
            let mut incoming = IncomingMessages::default();
            let reply = incoming.accept(close.clone()).unwrap().unwrap();
            let mut tx = PendingFrame::default();
            tx.queue(&reply).unwrap();
            let mut output = ShortWriter {
                credit: split,
                flush_blocked: true,
                ..ShortWriter::default()
            };
            let mut task = Context::from_waker(Waker::noop());
            {
                let mut receive = Box::pin(poll_fn(|task| {
                    poll_message_ready(&mut output, &mut tx, &mut incoming, task)
                }));
                assert!(receive.as_mut().poll(&mut task).is_pending());
            }
            assert_eq!(output.bytes, expected[..split]);
            assert!(
                incoming.ready.is_some(),
                "close event is retained while its reply is pending"
            );
            output.credit = usize::MAX;
            output.flush_blocked = false;
            let event = match poll_message_ready(&mut output, &mut tx, &mut incoming, &mut task) {
                Poll::Ready(Ok(Some(event))) => event,
                other => panic!("retained close was lost: {other:?}"),
            };
            assert_eq!(event, Message::Close(Some(1000), Some("done".to_owned())));
            assert_eq!(output.bytes, expected);
            assert!(matches!(
                poll_message_ready(&mut output, &mut tx, &mut incoming, &mut task),
                Poll::Ready(Err(_))
            ));
            tx.queue(&close).unwrap();
            assert!(matches!(
                tx.poll_flush(&mut output, &mut task),
                Poll::Ready(Ok(()))
            ));
            assert_eq!(output.bytes, expected, "close is only sent once");
            assert!(
                tx.queue(&Frame {
                    fin: true,
                    opcode: OpCode::Text,
                    payload: b"late".to_vec()
                })
                .is_err()
            );
        }
    }

    #[test]
    fn protocol_error_survives_cancelled_close_reply() {
        let mut incoming = IncomingMessages::default();
        let error = incoming
            .accept(Frame {
                fin: true,
                opcode: OpCode::Continuation,
                payload: Vec::new(),
            })
            .unwrap_err();
        incoming.reject(error);
        let mut tx = PendingFrame::default();
        tx.queue(&Frame {
            fin: true,
            opcode: OpCode::Close,
            payload: 1002_u16.to_be_bytes().to_vec(),
        })
        .unwrap();
        let mut output = ShortWriter {
            credit: 1,
            ..ShortWriter::default()
        };
        let mut task = Context::from_waker(Waker::noop());
        {
            let mut receive = Box::pin(poll_fn(|task| {
                poll_message_ready(&mut output, &mut tx, &mut incoming, task)
            }));
            assert!(receive.as_mut().poll(&mut task).is_pending());
        }
        output.credit = usize::MAX;
        assert!(matches!(
            poll_message_ready(&mut output, &mut tx, &mut incoming, &mut task),
            Poll::Ready(Err(WebSocketError::Protocol(
                "unexpected continuation frame"
            )))
        ));
        assert_eq!(output.bytes, b"\x88\x02\x03\xea");
    }

    #[test]
    fn fragmented_binary_survives_cancelled_pong_reply() {
        let mut incoming = IncomingMessages::default();
        incoming
            .accept(Frame {
                fin: false,
                opcode: OpCode::Binary,
                payload: vec![0xff, 0],
            })
            .unwrap();
        let pong = incoming
            .accept(Frame {
                fin: true,
                opcode: OpCode::Ping,
                payload: b"probe".to_vec(),
            })
            .unwrap()
            .unwrap();
        let mut tx = PendingFrame::default();
        tx.queue(&pong).unwrap();
        let mut output = ShortWriter {
            credit: 2,
            ..ShortWriter::default()
        };
        let mut task = Context::from_waker(Waker::noop());
        {
            let mut receive = Box::pin(poll_fn(|task| {
                poll_message_ready(&mut output, &mut tx, &mut incoming, task)
            }));
            assert!(receive.as_mut().poll(&mut task).is_pending());
        }
        output.credit = usize::MAX;
        assert!(matches!(
            poll_message_ready(&mut output, &mut tx, &mut incoming, &mut task),
            Poll::Ready(Ok(None))
        ));
        incoming
            .accept(Frame {
                fin: true,
                opcode: OpCode::Continuation,
                payload: vec![0x80, 5],
            })
            .unwrap();
        let event = match poll_message_ready(&mut output, &mut tx, &mut incoming, &mut task) {
            Poll::Ready(Ok(Some(event))) => event,
            other => panic!("fragmented binary message was lost: {other:?}"),
        };
        assert_eq!(event, Message::Binary(vec![0xff, 0, 0x80, 5]));
        assert_eq!(output.bytes, b"\x8a\x05probe");
    }

    #[test]
    fn accept_key_known_vector() {
        // RFC 6455 example
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let accept = websocket_accept_from_key(key).unwrap();
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn base64_roundtrip_small() {
        let data = b"hello world";
        let enc = base64_encode(data);
        let dec = base64_decode(&enc).unwrap();
        assert_eq!(dec, data);
    }

    #[test]
    fn close_payload_validation() {
        assert!(is_valid_close_payload(&[]));
        assert!(!is_valid_close_payload(&[0x03]));
        assert!(!is_valid_close_payload(&[0x03, 0xEE])); // 1006 cannot be sent
        assert!(is_valid_close_payload(&[0x03, 0xE8])); // 1000
        assert!(is_valid_close_payload(&[0x03, 0xE8, b'o', b'k']));
        assert!(!is_valid_close_payload(&[0x03, 0xE8, 0xFF])); // invalid utf-8 reason
    }

    #[test]
    fn build_close_payload_rejects_invalid_code() {
        let err = build_close_payload(1006, None).expect_err("1006 must be rejected");
        assert!(matches!(err, WebSocketError::Protocol(_)));
    }

    #[test]
    fn build_close_payload_truncates_on_utf8_boundary() {
        let reason = "é".repeat(100); // 200 bytes UTF-8.
        let payload = build_close_payload(1000, Some(&reason)).expect("payload");
        assert!(payload.len() <= MAX_CONTROL_PAYLOAD_BYTES);
        let reason_bytes = &payload[2..];
        assert!(
            std::str::from_utf8(reason_bytes).is_ok(),
            "close reason must remain valid UTF-8"
        );
    }

    #[test]
    fn outgoing_frame_validation_rejects_fragmented_control() {
        let frame = Frame {
            fin: false,
            opcode: OpCode::Ping,
            payload: vec![],
        };
        let err = validate_outgoing_frame(&frame).expect_err("fragmented control frame must fail");
        assert!(matches!(err, WebSocketError::Protocol(_)));
    }

    #[test]
    fn outgoing_frame_validation_rejects_oversized_control() {
        let frame = Frame {
            fin: true,
            opcode: OpCode::Pong,
            payload: vec![0; MAX_CONTROL_PAYLOAD_BYTES + 1],
        };
        let err = validate_outgoing_frame(&frame).expect_err("oversized control frame must fail");
        assert!(matches!(err, WebSocketError::Protocol(_)));
    }

    #[test]
    fn outgoing_frame_validation_rejects_invalid_close_payload() {
        // 1006 is not a sendable close code.
        let frame = Frame {
            fin: true,
            opcode: OpCode::Close,
            payload: 1006u16.to_be_bytes().to_vec(),
        };
        let err = validate_outgoing_frame(&frame).expect_err("invalid close payload must fail");
        assert!(matches!(err, WebSocketError::Protocol(_)));
    }

    #[test]
    fn outgoing_frame_validation_accepts_data_frames() {
        let frame = Frame {
            fin: false,
            opcode: OpCode::Text,
            payload: vec![0; MAX_CONTROL_PAYLOAD_BYTES + 10],
        };
        assert!(validate_outgoing_frame(&frame).is_ok());
    }
}
