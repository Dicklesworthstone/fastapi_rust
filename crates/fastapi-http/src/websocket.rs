//! WebSocket protocol implementation (RFC 6455).
//!
//! This module provides a complete WebSocket implementation built on asupersync's
//! I/O primitives, with no external dependencies for SHA-1 or base64.
//!
//! # Architecture
//!
//! The implementation is layered:
//!
//! 1. **Handshake** — HTTP upgrade negotiation (101 Switching Protocols)
//! 2. **Frame codec** — Binary frame parsing/encoding per RFC 6455 §5
//! 3. **WebSocket** — High-level API matching FastAPI/Starlette semantics
//!
//! # Example
//!
//! ```ignore
//! use fastapi_http::websocket::{WebSocket, Message};
//!
//! async fn handler(mut ws: WebSocket) {
//!     ws.accept(None).await.unwrap();
//!     loop {
//!         match ws.receive().await {
//!             Ok(Message::Text(text)) => {
//!                 ws.send_text(&text).await.unwrap();
//!             }
//!             Ok(Message::Close(_, _)) | Err(_) => break,
//!             Ok(Message::Binary(_)) => {}
//!             Ok(Message::Ping(_) | Message::Pong(_)) => unreachable!(),
//!         }
//!     }
//! }
//! ```

use asupersync::io::{AsyncRead, AsyncWrite};
use asupersync::net::TcpStream;
pub use fastapi_core::WebSocketOpCode as Opcode;
use fastapi_core::{WebSocket as FramedWebSocket, WebSocketFrame};
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

// ============================================================================
// SHA-1 (RFC 3174) — minimal, safe implementation for WebSocket handshake
// ============================================================================

/// SHA-1 digest (20 bytes / 160 bits).
///
/// Standard SHA-1 variable names (a-e, h0-h4, w[]) follow RFC 3174 exactly.
#[allow(clippy::many_single_char_names)]
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    // Pre-processing: pad message
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    // Process each 512-bit (64-byte) block
    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (idx, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                block[idx * 4],
                block[idx * 4 + 1],
                block[idx * 4 + 2],
                block[idx * 4 + 3],
            ]);
        }
        for idx in 16..80 {
            w[idx] = (w[idx - 3] ^ w[idx - 8] ^ w[idx - 14] ^ w[idx - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);

        #[allow(clippy::needless_range_loop)]
        for idx in 0..80 {
            let (f, k) = match idx {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999_u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1_u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC_u32),
                _ => (b ^ c ^ d, 0xCA62_C1D6_u32),
            };

            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[idx]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut result = [0u8; 20];
    result[0..4].copy_from_slice(&h0.to_be_bytes());
    result[4..8].copy_from_slice(&h1.to_be_bytes());
    result[8..12].copy_from_slice(&h2.to_be_bytes());
    result[12..16].copy_from_slice(&h3.to_be_bytes());
    result[16..20].copy_from_slice(&h4.to_be_bytes());
    result
}

// ============================================================================
// Base64 encoding — minimal implementation for handshake accept key
// ============================================================================

const BASE64_CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Base64-encode bytes to a string.
fn base64_encode(data: &[u8]) -> String {
    let mut result = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        result.push(BASE64_CHARS[((triple >> 18) & 0x3F) as usize] as char);
        result.push(BASE64_CHARS[((triple >> 12) & 0x3F) as usize] as char);

        if chunk.len() > 1 {
            result.push(BASE64_CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }

        if chunk.len() > 2 {
            result.push(BASE64_CHARS[(triple & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}

// ============================================================================
// WebSocket constants (RFC 6455)
// ============================================================================

/// The WebSocket GUID used in the handshake (RFC 6455 §4.2.2).
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Default maximum frame payload size (16 MiB).
pub const DEFAULT_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

/// Default maximum message size (64 MiB, for multi-frame messages).
pub const DEFAULT_MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

// ============================================================================
// Types
// ============================================================================

/// WebSocket close status code (RFC 6455 §7.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseCode {
    /// Normal closure (1000).
    Normal,
    /// Endpoint going away (1001).
    GoingAway,
    /// Protocol error (1002).
    ProtocolError,
    /// Unsupported data type (1003).
    UnsupportedData,
    /// No status code present (1005) — must not be sent in a frame.
    NoStatusReceived,
    /// Abnormal closure (1006) — must not be sent in a frame.
    AbnormalClosure,
    /// Invalid payload data (1007).
    InvalidPayload,
    /// Policy violation (1008).
    PolicyViolation,
    /// Message too big (1009).
    MessageTooBig,
    /// Missing expected extension (1010).
    MandatoryExtension,
    /// Internal server error (1011).
    InternalError,
    /// Service restart (1012).
    ServiceRestart,
    /// Try again later (1013).
    TryAgainLater,
    /// Bad gateway (1014).
    BadGateway,
    /// Application-defined or registered code in the 3000-4999 range.
    Application(u16),
}

impl CloseCode {
    /// Convert to the 2-byte wire representation.
    pub fn to_u16(self) -> u16 {
        match self {
            Self::Normal => 1000,
            Self::GoingAway => 1001,
            Self::ProtocolError => 1002,
            Self::UnsupportedData => 1003,
            Self::NoStatusReceived => 1005,
            Self::AbnormalClosure => 1006,
            Self::InvalidPayload => 1007,
            Self::PolicyViolation => 1008,
            Self::MessageTooBig => 1009,
            Self::MandatoryExtension => 1010,
            Self::InternalError => 1011,
            Self::ServiceRestart => 1012,
            Self::TryAgainLater => 1013,
            Self::BadGateway => 1014,
            Self::Application(code) => code,
        }
    }

    /// Parse from a 2-byte wire value.
    pub fn from_u16(code: u16) -> Self {
        match code {
            1000 => Self::Normal,
            1001 => Self::GoingAway,
            1002 => Self::ProtocolError,
            1003 => Self::UnsupportedData,
            1005 => Self::NoStatusReceived,
            1006 => Self::AbnormalClosure,
            1007 => Self::InvalidPayload,
            1008 => Self::PolicyViolation,
            1009 => Self::MessageTooBig,
            1010 => Self::MandatoryExtension,
            1011 => Self::InternalError,
            1012 => Self::ServiceRestart,
            1013 => Self::TryAgainLater,
            1014 => Self::BadGateway,
            3000..=4999 => Self::Application(code),
            _ => Self::ProtocolError,
        }
    }
}

impl std::fmt::Display for CloseCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_u16())
    }
}

/// A WebSocket message (assembled from one or more frames).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// UTF-8 text message.
    Text(String),
    /// Binary message.
    Binary(Vec<u8>),
    /// Ping with optional payload (max 125 bytes).
    Ping(Vec<u8>),
    /// Pong with optional payload (max 125 bytes).
    Pong(Vec<u8>),
    /// Close with optional code and reason.
    Close(Option<CloseCode>, Option<String>),
}

/// WebSocket error type.
#[derive(Debug)]
pub enum WebSocketError {
    /// I/O error on the underlying stream.
    Io(io::Error),
    /// Protocol violation.
    Protocol(String),
    /// Connection closed.
    ConnectionClosed,
    /// Frame or message exceeds configured size limit.
    MessageTooLarge { size: usize, limit: usize },
    /// Invalid UTF-8 in a text message.
    InvalidUtf8,
    /// Handshake failed.
    HandshakeFailed(String),
}

impl std::fmt::Display for WebSocketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "WebSocket I/O error: {e}"),
            Self::Protocol(msg) => write!(f, "WebSocket protocol error: {msg}"),
            Self::ConnectionClosed => write!(f, "WebSocket connection closed"),
            Self::MessageTooLarge { size, limit } => {
                write!(
                    f,
                    "WebSocket message too large: {size} bytes (limit: {limit})"
                )
            }
            Self::InvalidUtf8 => write!(f, "WebSocket: invalid UTF-8 in text message"),
            Self::HandshakeFailed(msg) => write!(f, "WebSocket handshake failed: {msg}"),
        }
    }
}

impl std::error::Error for WebSocketError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for WebSocketError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<fastapi_core::WebSocketError> for WebSocketError {
    fn from(error: fastapi_core::WebSocketError) -> Self {
        match error {
            fastapi_core::WebSocketError::Io(error) => Self::Io(error),
            fastapi_core::WebSocketError::Protocol("unexpected EOF" | "websocket closed") => {
                Self::ConnectionClosed
            }
            fastapi_core::WebSocketError::Protocol(message) => Self::Protocol(message.to_owned()),
            fastapi_core::WebSocketError::Utf8(_) => Self::InvalidUtf8,
            fastapi_core::WebSocketError::MessageTooLarge { size, limit } => {
                Self::MessageTooLarge { size, limit }
            }
        }
    }
}

/// Configuration for WebSocket connections.
#[derive(Debug, Clone)]
pub struct WebSocketConfig {
    /// Maximum frame payload size in bytes.
    pub max_frame_size: usize,
    /// Maximum message size in bytes (for multi-frame messages).
    pub max_message_size: usize,
}

impl Default for WebSocketConfig {
    fn default() -> Self {
        Self {
            max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        }
    }
}

// ============================================================================
// Handshake
// ============================================================================

/// Compute the `Sec-WebSocket-Accept` value from the client's
/// `Sec-WebSocket-Key` header (RFC 6455 §4.2.2 step 4).
pub fn accept_key(client_key: &str) -> String {
    let mut input = String::with_capacity(client_key.len() + WS_GUID.len());
    input.push_str(client_key.trim());
    input.push_str(WS_GUID);
    base64_encode(&sha1(input.as_bytes()))
}

/// Connection and Upgrade use list syntax, including across field lines.
pub(crate) fn contains_header_token<'a>(
    mut fields: impl Iterator<Item = &'a [u8]>,
    token: &[u8],
) -> bool {
    fields.any(|field| {
        field
            .split(|&byte| byte == b',')
            .any(|part| part.trim_ascii().eq_ignore_ascii_case(token))
    })
}

/// RFC 6455 permits exactly one key and one version in an opening request.
pub(crate) fn single_handshake_field<'a>(
    mut fields: impl Iterator<Item = &'a [u8]>,
) -> Option<&'a str> {
    let value = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    std::str::from_utf8(value.trim_ascii()).ok()
}

/// Validate that an HTTP request is a valid WebSocket upgrade request.
///
/// Checks (RFC 6455 §4.2.1):
/// - Method is GET
/// - `Upgrade: websocket` header present (case-insensitive)
/// - `Connection: upgrade` header present (case-insensitive)
/// - `Sec-WebSocket-Key` header present and non-empty
/// - `Sec-WebSocket-Version: 13` header present
///
/// Returns the `Sec-WebSocket-Key` value on success.
pub fn validate_upgrade_request(
    method: &str,
    headers: &[(String, Vec<u8>)],
) -> Result<String, WebSocketError> {
    // Must be GET
    if !method.eq_ignore_ascii_case("GET") {
        return Err(WebSocketError::HandshakeFailed(
            "WebSocket upgrade requires GET method".into(),
        ));
    }

    let fields = |name: &'static str| {
        headers
            .iter()
            .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
    };

    // Check Upgrade header
    if !contains_header_token(fields("upgrade"), b"websocket") {
        return Err(WebSocketError::HandshakeFailed(
            "Upgrade header must contain 'websocket'".into(),
        ));
    }

    // Check Connection header
    if !contains_header_token(fields("connection"), b"upgrade") {
        return Err(WebSocketError::HandshakeFailed(
            "Connection header must contain 'upgrade'".into(),
        ));
    }

    // Check Sec-WebSocket-Key
    let key = single_handshake_field(fields("sec-websocket-key")).ok_or_else(|| {
        WebSocketError::HandshakeFailed("expected a single Sec-WebSocket-Key header".into())
    })?;
    if key.is_empty() {
        return Err(WebSocketError::HandshakeFailed(
            "Sec-WebSocket-Key must not be empty".into(),
        ));
    }
    if fastapi_core::websocket_accept_from_key(key).is_err() {
        return Err(WebSocketError::HandshakeFailed(
            "invalid Sec-WebSocket-Key (must be valid base64 with 16 decoded bytes)".into(),
        ));
    }

    // Check Sec-WebSocket-Version
    let version = single_handshake_field(fields("sec-websocket-version")).ok_or_else(|| {
        WebSocketError::HandshakeFailed("expected a single Sec-WebSocket-Version header".into())
    })?;
    if version != "13" {
        return Err(WebSocketError::HandshakeFailed(format!(
            "unsupported WebSocket version: {version} (expected 13)"
        )));
    }

    Ok(key.to_string())
}

fn is_valid_subprotocol_token(value: &str) -> bool {
    // RFC 6455 references HTTP token syntax: 1*<any CHAR except CTLs or separators>.
    // Restrict to visible ASCII token chars and reject separators/whitespace.
    const SEPARATORS: &str = "()<>@,;:\\\"/[]?={} \t";
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii() && (0x21..=0x7E).contains(&b) && !SEPARATORS.contains(b as char))
}

/// Build the HTTP 101 Switching Protocols response bytes for a WebSocket upgrade.
///
/// If `subprotocol` is provided, includes `Sec-WebSocket-Protocol` in the response.
pub fn build_accept_response(
    client_key: &str,
    subprotocol: Option<&str>,
) -> Result<Vec<u8>, WebSocketError> {
    let accept = accept_key(client_key);
    let mut response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n"
    );
    if let Some(proto) = subprotocol {
        if !is_valid_subprotocol_token(proto) {
            return Err(WebSocketError::HandshakeFailed(
                "invalid Sec-WebSocket-Protocol token".into(),
            ));
        }
        response.push_str(&format!("Sec-WebSocket-Protocol: {proto}\r\n"));
    }
    response.push_str("\r\n");
    Ok(response.into_bytes())
}

// ============================================================================
// Retained opening handshake
// ============================================================================

struct PendingHandshake {
    bytes: Vec<u8>,
    offset: usize,
    subprotocol: Option<String>,
}

impl PendingHandshake {
    fn poll_flush<S: AsyncWrite + Unpin>(
        &mut self,
        stream: &mut S,
        task: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let mut writes = 0;
        while self.offset < self.bytes.len() {
            if writes == 32 {
                task.waker().wake_by_ref();
                return Poll::Pending;
            }
            let written =
                ready!(Pin::new(&mut *stream).poll_write(task, &self.bytes[self.offset..]))?;
            if written == 0 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "websocket handshake write zero",
                )));
            }
            self.offset += written;
            writes += 1;
        }
        Pin::new(stream).poll_flush(task)
    }
}

// ============================================================================
// WebSocket — high-level API
// ============================================================================

/// Connection state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WsState {
    /// Upgrade request received but not yet accepted.
    Pending,
    /// Handshake complete, frames can be sent/received.
    Open,
    /// Close frame sent, waiting for peer's close response.
    CloseSent,
    /// Connection fully closed.
    Closed,
}

enum Transport<S> {
    Handshake(S),
    Framed(FramedWebSocket<S>),
}

/// A WebSocket connection.
///
/// Wraps native asupersync I/O, defaulting to `TcpStream`, and provides
/// a high-level API matching FastAPI/Starlette semantics. Frame and message
/// progress is owned by the same codec used by application WebSocket routes.
/// Cancelling an operation retains its progress; use [`Self::flush`] to finish
/// an abandoned send without submitting the same message again.
///
/// # Lifecycle
///
/// 1. Created by the server after detecting an upgrade request
/// 2. Handler calls [`accept()`](WebSocket::accept) to complete the handshake
/// 3. Handler sends/receives messages
/// 4. Handler calls [`close()`](WebSocket::close) or the peer closes
///
/// # Example
///
/// ```ignore
/// async fn chat(mut ws: WebSocket) {
///     ws.accept(None).await.unwrap();
///     while let Ok(msg) = ws.receive().await {
///         match msg {
///             Message::Text(text) => {
///                 ws.send_text(&format!("echo: {text}")).await.unwrap();
///             }
///             Message::Binary(_data) => {}
///             // receive() auto-replies to ping and does not surface pong.
///             Message::Ping(_) | Message::Pong(_) => unreachable!(),
///             Message::Close(_, _) => break,
///         }
///     }
///     ws.close(CloseCode::Normal, None).await.ok();
/// }
/// ```
pub struct WebSocket<S = TcpStream> {
    transport: Option<Transport<S>>,
    handshake: Option<PendingHandshake>,
    pending_close: Option<WebSocketFrame>,
    state: WsState,
    client_key: String,
    config: WebSocketConfig,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WebSocket<S> {
    /// Create a new WebSocket from native I/O awaiting its opening handshake.
    ///
    /// The `client_key` is the `Sec-WebSocket-Key` header value from the
    /// upgrade request.
    pub fn new(stream: S, client_key: String) -> Self {
        Self::with_config(stream, client_key, WebSocketConfig::default())
    }

    /// Create a new WebSocket with custom configuration.
    pub fn with_config(stream: S, client_key: String, config: WebSocketConfig) -> Self {
        Self {
            transport: Some(Transport::Handshake(stream)),
            handshake: None,
            pending_close: None,
            state: WsState::Pending,
            client_key,
            config,
        }
    }

    /// Complete the WebSocket handshake by sending the 101 response.
    ///
    /// Optionally specify a subprotocol to include in the response.
    /// Once output is queued, its selection is immutable. Retrying with the
    /// same selection or calling [`Self::flush`] resumes its exact byte offset.
    ///
    /// # Errors
    ///
    /// Returns an error if the handshake has already been completed or
    /// if writing the response fails.
    pub async fn accept(&mut self, subprotocol: Option<&str>) -> Result<(), WebSocketError> {
        if self.state != WsState::Pending {
            return Err(WebSocketError::Protocol(
                "accept() called on non-pending WebSocket".into(),
            ));
        }

        if let Some(pending) = &self.handshake {
            if pending.subprotocol.as_deref() != subprotocol {
                return Err(WebSocketError::HandshakeFailed(
                    "cannot change a queued WebSocket subprotocol".into(),
                ));
            }
        } else {
            self.handshake = Some(PendingHandshake {
                bytes: build_accept_response(&self.client_key, subprotocol)?,
                offset: 0,
                subprotocol: subprotocol.map(str::to_owned),
            });
        }
        self.flush().await
    }

    /// Finish retained handshake, message, or close output without replaying bytes.
    ///
    /// An interrupted operation can be retried. Other I/O failures permanently
    /// close the connection. A cancelled close remains queued even while an
    /// earlier message is still being flushed.
    pub async fn flush(&mut self) -> Result<(), WebSocketError> {
        if self.state == WsState::Pending {
            return self.flush_handshake().await;
        }
        self.ensure_can_receive()?;
        let result = match (&mut self.transport, &self.pending_close) {
            (Some(Transport::Framed(socket)), Some(close)) => socket.write_frame(close).await,
            (Some(Transport::Framed(socket)), None) => socket.flush().await,
            _ => unreachable!("accepted WebSocket owns its framed transport"),
        };
        self.output_result(result)?;
        self.pending_close = None;
        Ok(())
    }

    async fn flush_handshake(&mut self) -> Result<(), WebSocketError> {
        let Some(pending) = &mut self.handshake else {
            return Err(WebSocketError::Protocol(
                "call accept() before flushing the handshake".into(),
            ));
        };
        let Some(Transport::Handshake(stream)) = &mut self.transport else {
            unreachable!("pending WebSocket owns its original transport");
        };
        if let Err(error) = poll_fn(|task| pending.poll_flush(stream, task)).await {
            if error.kind() != io::ErrorKind::Interrupted {
                self.terminate();
            }
            return Err(error.into());
        }
        let Some(Transport::Handshake(stream)) = self.transport.take() else {
            unreachable!("completed handshake transfers its original transport");
        };
        self.transport = Some(Transport::Framed(FramedWebSocket::with_receive_limits(
            stream,
            Vec::new(),
            self.config.max_frame_size,
            self.config.max_message_size,
        )));
        self.handshake = None;
        self.state = WsState::Open;
        Ok(())
    }

    /// Receive the next message from the client.
    ///
    /// Automatically responds to ping frames with pong. Returns text,
    /// binary, and close messages to the caller.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed or a protocol
    /// violation occurs.
    pub async fn receive(&mut self) -> Result<Message, WebSocketError> {
        self.ensure_can_receive()?;
        // The codec owns automatic replies and their retained receive outcome.
        // Let it preserve an original protocol error if that reply fails.
        if self.pending_close.is_some() {
            self.flush().await?;
        }
        match self.framed().read_message().await {
            Ok(fastapi_core::WebSocketMessage::Text(text)) => Ok(Message::Text(text)),
            Ok(fastapi_core::WebSocketMessage::Binary(bytes)) => Ok(Message::Binary(bytes)),
            Ok(fastapi_core::WebSocketMessage::Close(code, reason)) => {
                self.terminate();
                Ok(Message::Close(code.map(CloseCode::from_u16), reason))
            }
            Err(error) => {
                if !matches!(&error, fastapi_core::WebSocketError::Io(io) if io.kind() == io::ErrorKind::Interrupted)
                {
                    self.terminate();
                }
                Err(error.into())
            }
        }
    }

    /// Send a text message.
    pub async fn send_text(&mut self, text: &str) -> Result<(), WebSocketError> {
        self.ensure_open()?;
        let result = self.framed().send_text(text).await;
        self.output_result(result)
    }

    /// Send a binary message.
    pub async fn send_bytes(&mut self, data: &[u8]) -> Result<(), WebSocketError> {
        self.ensure_open()?;
        let result = self.framed().send_bytes(data).await;
        self.output_result(result)
    }

    /// Receive a text message.
    ///
    /// Skips pong messages, auto-responds to pings. Returns an error
    /// if a binary or close message is received.
    pub async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        match self.receive().await? {
            Message::Text(text) => Ok(text),
            Message::Close(code, reason) => Err(WebSocketError::Protocol(format!(
                "expected text, got close (code={code:?}, reason={reason:?})"
            ))),
            other => Err(WebSocketError::Protocol(format!(
                "expected text message, got {other:?}"
            ))),
        }
    }

    /// Receive a binary message.
    ///
    /// Skips pong messages, auto-responds to pings. Returns an error
    /// if a text or close message is received.
    pub async fn receive_bytes(&mut self) -> Result<Vec<u8>, WebSocketError> {
        match self.receive().await? {
            Message::Binary(data) => Ok(data),
            Message::Close(code, reason) => Err(WebSocketError::Protocol(format!(
                "expected binary, got close (code={code:?}, reason={reason:?})"
            ))),
            other => Err(WebSocketError::Protocol(format!(
                "expected binary message, got {other:?}"
            ))),
        }
    }

    /// Send a ping frame with optional payload.
    pub async fn ping(&mut self, data: &[u8]) -> Result<(), WebSocketError> {
        self.ensure_open()?;
        if data.len() > 125 {
            return Err(WebSocketError::Protocol(
                "ping payload must not exceed 125 bytes".into(),
            ));
        }
        let result = self.framed().ping(data).await;
        self.output_result(result)
    }

    /// Send a pong frame with optional payload.
    pub async fn pong(&mut self, data: &[u8]) -> Result<(), WebSocketError> {
        self.ensure_open()?;
        if data.len() > 125 {
            return Err(WebSocketError::Protocol(
                "pong payload must not exceed 125 bytes".into(),
            ));
        }
        let result = self.framed().send_pong(data).await;
        self.output_result(result)
    }

    /// Initiate a close handshake.
    ///
    /// Sends a close frame and transitions to `CloseSent`. The peer should
    /// respond with its own close frame.
    pub async fn close(
        &mut self,
        code: CloseCode,
        reason: Option<&str>,
    ) -> Result<(), WebSocketError> {
        if self.state == WsState::Closed {
            return Ok(());
        }
        if self.state == WsState::Pending {
            self.terminate();
            return Ok(());
        }
        if self.state == WsState::CloseSent {
            return self.flush().await;
        }
        let close = WebSocketFrame::close(code.to_u16(), reason).map_err(WebSocketError::from)?;
        self.pending_close = Some(close);
        self.state = WsState::CloseSent;
        self.flush().await
    }

    fn framed(&mut self) -> &mut FramedWebSocket<S> {
        match &mut self.transport {
            Some(Transport::Framed(socket)) => socket,
            _ => unreachable!("accepted WebSocket owns its framed transport"),
        }
    }

    fn output_result(
        &mut self,
        result: Result<(), fastapi_core::WebSocketError>,
    ) -> Result<(), WebSocketError> {
        if matches!(
            &result,
            Err(fastapi_core::WebSocketError::Protocol("websocket closed"))
        ) {
            // A cancelled receive can retain the peer's close after its reply.
            // Stop advertising writes while leaving that receive outcome intact.
            self.state = WsState::CloseSent;
        }
        if result.as_ref().is_err_and(|error| match error {
            fastapi_core::WebSocketError::Io(error) => error.kind() != io::ErrorKind::Interrupted,
            fastapi_core::WebSocketError::Protocol("websocket output failed") => true,
            _ => false,
        }) {
            self.terminate();
        }
        result.map_err(WebSocketError::from)
    }

    fn terminate(&mut self) {
        self.state = WsState::Closed;
        let transport = self.transport.take();
        let handshake = self.handshake.take();
        let close = self.pending_close.take();
        drop((transport, handshake, close));
    }

    /// Returns `true` if the connection is open and can send/receive messages.
    pub fn is_open(&self) -> bool {
        self.state == WsState::Open
    }

    /// Returns the current connection state.
    pub fn state(&self) -> &'static str {
        match self.state {
            WsState::Pending => "pending",
            WsState::Open => "open",
            WsState::CloseSent => "close_sent",
            WsState::Closed => "closed",
        }
    }

    fn ensure_open(&self) -> Result<(), WebSocketError> {
        match self.state {
            WsState::Open => Ok(()),
            WsState::Pending => Err(WebSocketError::Protocol(
                "must call accept() before sending/receiving".into(),
            )),
            WsState::CloseSent | WsState::Closed => Err(WebSocketError::ConnectionClosed),
        }
    }

    fn ensure_can_receive(&self) -> Result<(), WebSocketError> {
        match self.state {
            WsState::Open | WsState::CloseSent => Ok(()),
            WsState::Pending => Err(WebSocketError::Protocol(
                "must call accept() before sending/receiving".into(),
            )),
            WsState::Closed => Err(WebSocketError::ConnectionClosed),
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use asupersync::io::ReadBuf;
    use std::future::Future;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::Waker;
    use std::time::{Duration, Instant};

    const CLIENT_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";

    #[derive(Default)]
    struct WireState {
        input: Vec<u8>,
        available: usize,
        consumed: usize,
        output: Vec<u8>,
        credit: usize,
        max_read: usize,
        max_write: usize,
        flush_ready: bool,
        read_error: Option<io::ErrorKind>,
        write_error: Option<io::ErrorKind>,
        flush_error: Option<io::ErrorKind>,
        read_waker: Option<Waker>,
        write_waker: Option<Waker>,
        flush_waker: Option<Waker>,
        drops: usize,
    }

    struct Wire(Arc<Mutex<WireState>>);

    impl Drop for Wire {
        fn drop(&mut self) {
            self.0.lock().unwrap().drops += 1;
        }
    }

    impl AsyncRead for Wire {
        fn poll_read(
            self: Pin<&mut Self>,
            task: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let mut wire = self.0.lock().unwrap();
            if let Some(kind) = wire.read_error.take() {
                return Poll::Ready(Err(io::Error::from(kind)));
            }
            let count = (wire.available - wire.consumed)
                .min(buffer.remaining())
                .min(wire.max_read);
            if count == 0 && buffer.remaining() != 0 {
                wire.read_waker = Some(task.waker().clone());
                return Poll::Pending;
            }
            buffer.put_slice(&wire.input[wire.consumed..wire.consumed + count]);
            wire.consumed += count;
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for Wire {
        fn poll_write(
            self: Pin<&mut Self>,
            task: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let mut wire = self.0.lock().unwrap();
            if let Some(kind) = wire.write_error.take() {
                return Poll::Ready(Err(io::Error::from(kind)));
            }
            let count = bytes.len().min(wire.credit).min(wire.max_write);
            if count == 0 && !bytes.is_empty() {
                wire.write_waker = Some(task.waker().clone());
                return Poll::Pending;
            }
            wire.output.extend_from_slice(&bytes[..count]);
            wire.credit -= count;
            Poll::Ready(Ok(count))
        }

        fn poll_flush(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<io::Result<()>> {
            let mut wire = self.0.lock().unwrap();
            if let Some(kind) = wire.flush_error.take() {
                return Poll::Ready(Err(io::Error::from(kind)));
            }
            if wire.flush_ready {
                Poll::Ready(Ok(()))
            } else {
                wire.flush_waker = Some(task.waker().clone());
                Poll::Pending
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll_flush(task)
        }
    }

    fn change_wire(wire: &Arc<Mutex<WireState>>, change: impl FnOnce(&mut WireState)) {
        let wakers = {
            let mut wire = wire.lock().unwrap();
            change(&mut wire);
            [
                wire.read_waker.take(),
                wire.write_waker.take(),
                wire.flush_waker.take(),
            ]
        };
        for waker in wakers.into_iter().flatten() {
            waker.wake();
        }
    }

    fn release_wire(wire: &Arc<Mutex<WireState>>) {
        change_wire(wire, |wire| {
            wire.available = wire.input.len();
            wire.credit = usize::MAX;
            wire.flush_ready = true;
        });
    }

    fn feed(wire: &Arc<Mutex<WireState>>, bytes: &[u8]) {
        change_wire(wire, |wire| {
            wire.input.extend_from_slice(bytes);
            wire.available = wire.input.len();
        });
    }

    fn connection(config: WebSocketConfig) -> (WebSocket<Wire>, Arc<Mutex<WireState>>) {
        let wire = Arc::new(Mutex::new(WireState {
            credit: usize::MAX,
            max_read: usize::MAX,
            max_write: usize::MAX,
            flush_ready: true,
            ..WireState::default()
        }));
        (
            WebSocket::with_config(Wire(Arc::clone(&wire)), CLIENT_KEY.into(), config),
            wire,
        )
    }

    fn poll_once<F: Future>(future: F) -> Poll<F::Output> {
        // Each call deliberately drops the operation future after one poll.
        std::pin::pin!(future)
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
    }

    fn ready_result<T>(
        future: impl Future<Output = Result<T, WebSocketError>>,
    ) -> Result<T, WebSocketError> {
        match poll_once(future) {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("operation unexpectedly remained pending"),
        }
    }

    fn open_connection(config: WebSocketConfig) -> (WebSocket<Wire>, Arc<Mutex<WireState>>) {
        let (mut socket, wire) = connection(config);
        ready_result(socket.accept(None)).unwrap();
        wire.lock().unwrap().output.clear();
        (socket, wire)
    }

    // Independent wire fixtures exercise the public API rather than its encoder.
    fn frame(fin: bool, opcode: u8, payload: &[u8], masked: bool) -> Vec<u8> {
        let mask_bit = if masked { 0x80 } else { 0 };
        let mut bytes = vec![(if fin { 0x80 } else { 0 }) | opcode];
        if payload.len() <= 125 {
            bytes.push(mask_bit | u8::try_from(payload.len()).unwrap());
        } else if let Ok(length) = u16::try_from(payload.len()) {
            bytes.push(mask_bit | 126);
            bytes.extend_from_slice(&length.to_be_bytes());
        } else {
            bytes.push(mask_bit | 127);
            bytes.extend_from_slice(&u64::try_from(payload.len()).unwrap().to_be_bytes());
        }
        if masked {
            let mask = [1, 2, 3, 4];
            bytes.extend_from_slice(&mask);
            bytes.extend(
                payload
                    .iter()
                    .enumerate()
                    .map(|(index, byte)| byte ^ mask[index & 3]),
            );
        } else {
            bytes.extend_from_slice(payload);
        }
        bytes
    }

    fn build_close_payload(
        code: CloseCode,
        reason: Option<&str>,
    ) -> Result<Vec<u8>, WebSocketError> {
        WebSocketFrame::close(code.to_u16(), reason)
            .map(|frame| frame.payload)
            .map_err(WebSocketError::from)
    }

    fn parse_close_payload(
        payload: &[u8],
    ) -> Result<(Option<CloseCode>, Option<String>), WebSocketError> {
        let (mut socket, wire) = open_connection(WebSocketConfig::default());
        feed(&wire, &frame(true, 8, payload, true));
        match ready_result(socket.receive())? {
            Message::Close(code, reason) => Ok((code, reason)),
            message => panic!("expected close, got {message:?}"),
        }
    }

    struct CountedTcp {
        stream: TcpStream,
        received: Arc<AtomicUsize>,
    }

    impl AsyncRead for CountedTcp {
        fn poll_read(
            self: Pin<&mut Self>,
            task: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            let before = buffer.filled().len();
            let result = Pin::new(&mut this.stream).poll_read(task, buffer);
            this.received
                .fetch_add(buffer.filled().len() - before, Ordering::SeqCst);
            result
        }
    }

    impl AsyncWrite for CountedTcp {
        fn poll_write(
            self: Pin<&mut Self>,
            task: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.get_mut().stream).poll_write(task, bytes)
        }

        fn poll_flush(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().stream).poll_flush(task)
        }

        fn poll_shutdown(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().stream).poll_shutdown(task)
        }
    }

    fn eventually<T>(mut operation: impl FnMut() -> Poll<Result<T, WebSocketError>>) -> T {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Poll::Ready(result) = operation() {
                return result.unwrap();
            }
            assert!(Instant::now() < deadline, "native I/O did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn native_tcp_resumes_an_abandoned_partial_frame_and_finishes_control_exchange() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.set_nodelay(true).unwrap();
        let (server, _) = listener.accept().unwrap();
        let received = Arc::new(AtomicUsize::new(0));
        let stream = CountedTcp {
            stream: TcpStream::try_from(server).unwrap(),
            received: Arc::clone(&received),
        };
        let mut socket = WebSocket::new(stream, CLIENT_KEY.into());
        eventually(|| poll_once(socket.accept(None)));
        let expected_handshake = build_accept_response(CLIENT_KEY, None).unwrap();
        let mut handshake = vec![0; expected_handshake.len()];
        client.read_exact(&mut handshake).unwrap();
        assert_eq!(handshake, expected_handshake);

        let payload = vec![0xa5; 130];
        let encoded = frame(true, 2, &payload, true);
        client.write_all(&encoded[..3]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while received.load(Ordering::SeqCst) < 3 {
            assert!(poll_once(socket.receive()).is_pending());
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            received.load(Ordering::SeqCst),
            3,
            "the dropped operation consumed an incomplete extended length"
        );
        client.write_all(&encoded[3..]).unwrap();
        assert_eq!(
            eventually(|| poll_once(socket.receive())),
            Message::Binary(payload)
        );

        let mut input = frame(false, 1, b"before ", true);
        input.extend(frame(true, 9, b"alive", true));
        input.extend(frame(true, 0, b"after", true));
        client.write_all(&input).unwrap();
        assert_eq!(
            eventually(|| poll_once(socket.receive())),
            Message::Text("before after".into())
        );
        let mut pong = [0; 7];
        client.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"\x8a\x05alive");
        client
            .write_all(&frame(true, 8, b"\x03\xe8", true))
            .unwrap();
        assert_eq!(
            eventually(|| poll_once(socket.receive())),
            Message::Close(Some(CloseCode::Normal), None)
        );
        let mut close = [0; 4];
        client.read_exact(&mut close).unwrap();
        assert_eq!(&close, b"\x88\x02\x03\xe8");
        assert_eq!(client.read(&mut [0; 1]).unwrap(), 0);
        assert_eq!(socket.state(), "closed");
    }

    #[test]
    fn test_sha1_empty() {
        let result = sha1(b"");
        let expected: [u8; 20] = [
            0xda, 0x39, 0xa3, 0xee, 0x5e, 0x6b, 0x4b, 0x0d, 0x32, 0x55, 0xbf, 0xef, 0x95, 0x60,
            0x18, 0x90, 0xaf, 0xd8, 0x07, 0x09,
        ];
        assert_eq!(result, expected);
    }

    #[test]
    fn abandoned_handshake_resumes_every_byte_and_keeps_its_selection() {
        let expected = build_accept_response(CLIENT_KEY, Some("chat")).unwrap();
        for cut in 0..=expected.len() {
            let (mut socket, wire) = connection(WebSocketConfig::default());
            change_wire(&wire, |wire| {
                wire.credit = cut;
                wire.flush_ready = cut != expected.len();
            });
            assert!(
                poll_once(socket.accept(Some("chat"))).is_pending(),
                "cut {cut}"
            );
            assert_eq!(socket.state(), "pending");
            assert_eq!(wire.lock().unwrap().output, expected[..cut]);
            assert!(matches!(
                ready_result(socket.send_text("early")),
                Err(WebSocketError::Protocol(_))
            ));
            assert!(matches!(
                ready_result(socket.accept(Some("other"))),
                Err(WebSocketError::HandshakeFailed(_))
            ));
            assert_eq!(wire.lock().unwrap().output, expected[..cut]);
            release_wire(&wire);
            if cut % 2 == 0 {
                ready_result(socket.accept(Some("chat"))).unwrap();
            } else {
                ready_result(socket.flush()).unwrap();
            }
            assert!(socket.is_open());
            assert_eq!(wire.lock().unwrap().output, expected);
            ready_result(socket.send_text("after")).unwrap();
            let mut complete = expected.clone();
            complete.extend(frame(true, 1, b"after", false));
            assert_eq!(wire.lock().unwrap().output, complete);
        }
        let (mut socket, wire) = connection(WebSocketConfig::default());
        assert!(matches!(
            ready_result(socket.accept(Some("chat\r\nInjected: value"))),
            Err(WebSocketError::HandshakeFailed(_))
        ));
        assert!(wire.lock().unwrap().output.is_empty());
        assert_eq!(socket.state(), "pending");
        ready_result(socket.accept(None)).unwrap();
    }

    #[test]
    fn abandoned_receive_retains_partial_header_mask_payload_and_read_ahead() {
        for size in [5, 130, 65_536] {
            let payload = vec![0xa5; size];
            let encoded = frame(true, 2, &payload, true);
            let cuts: Vec<_> = if size < 1000 {
                (0..encoded.len()).collect()
            } else {
                vec![0, 1, 2, 3, 4, 9, 10, 11, 13, 14, 100, encoded.len() - 1]
            };
            for cut in cuts {
                let (mut socket, wire) = open_connection(WebSocketConfig::default());
                change_wire(&wire, |wire| {
                    wire.input.extend_from_slice(&encoded);
                    wire.input.extend(frame(true, 1, b"next", true));
                    wire.available = cut;
                });
                assert!(
                    poll_once(socket.receive()).is_pending(),
                    "size {size}, cut {cut}"
                );
                assert_eq!(wire.lock().unwrap().consumed, cut);
                release_wire(&wire);
                assert_eq!(
                    ready_result(socket.receive()).unwrap(),
                    Message::Binary(payload.clone())
                );
                assert_eq!(
                    ready_result(socket.receive()).unwrap(),
                    Message::Text("next".into())
                );
                assert!(wire.lock().unwrap().output.is_empty());
            }
        }
    }

    #[test]
    fn abandoned_fragment_receive_retains_utf8_and_exactly_one_pong() {
        let pong = frame(true, 10, b"alive", false);
        for opcode in [1, 2] {
            for cut in 0..=pong.len() {
                let (mut socket, wire) = open_connection(WebSocketConfig::default());
                let mut input = frame(false, opcode, &[0xf0, 0x9f], true);
                input.extend(frame(true, 9, b"alive", true));
                input.extend(frame(true, 0, &[0x92, 0xbe], true));
                feed(&wire, &input);
                change_wire(&wire, |wire| {
                    wire.credit = cut;
                    wire.flush_ready = cut != pong.len();
                });
                assert!(poll_once(socket.receive()).is_pending());
                assert_eq!(wire.lock().unwrap().output, pong[..cut]);
                release_wire(&wire);
                let expected = if opcode == 1 {
                    Message::Text("💾".into())
                } else {
                    Message::Binary(vec![0xf0, 0x9f, 0x92, 0xbe])
                };
                assert_eq!(ready_result(socket.receive()).unwrap(), expected);
                assert_eq!(wire.lock().unwrap().output, pong);
            }
        }
    }

    #[test]
    fn abandoned_send_flushes_once_before_the_next_message() {
        let payload = vec![b'x'; 130];
        for opcode in [1, 2] {
            let encoded = frame(true, opcode, &payload, false);
            for cut in 0..=encoded.len() {
                let (mut socket, wire) = open_connection(WebSocketConfig::default());
                change_wire(&wire, |wire| {
                    wire.credit = cut;
                    wire.flush_ready = cut != encoded.len();
                });
                let result = if opcode == 1 {
                    poll_once(socket.send_text(std::str::from_utf8(&payload).unwrap()))
                } else {
                    poll_once(socket.send_bytes(&payload))
                };
                assert!(result.is_pending());
                assert_eq!(wire.lock().unwrap().output, encoded[..cut]);
                release_wire(&wire);
                ready_result(socket.flush()).unwrap();
                assert_eq!(wire.lock().unwrap().output, encoded);
                ready_result(socket.send_text("next")).unwrap();
                let mut expected = encoded.clone();
                expected.extend(frame(true, 1, b"next", false));
                assert_eq!(wire.lock().unwrap().output, expected);
            }
        }
    }

    #[test]
    fn test_sha1_abc() {
        let result = sha1(b"abc");
        let expected: [u8; 20] = [
            0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78, 0x50,
            0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d,
        ];
        assert_eq!(result, expected);
    }

    #[test]
    fn test_base64_encode() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn cancelled_close_remembers_intent_while_an_earlier_send_is_blocked() {
        let before = frame(true, 1, b"before", false);
        let close = frame(true, 8, b"\x03\xe8bye", false);
        for credit in 0..=before.len() + close.len() {
            let (mut socket, wire) = open_connection(WebSocketConfig::default());
            change_wire(&wire, |wire| wire.credit = 0);
            assert!(poll_once(socket.send_text("before")).is_pending());
            change_wire(&wire, |wire| {
                wire.credit = credit;
                wire.flush_ready = credit != before.len() + close.len();
            });
            assert!(poll_once(socket.close(CloseCode::Normal, Some("bye"))).is_pending());
            assert_eq!(socket.state(), "close_sent");
            assert!(matches!(
                ready_result(socket.send_text("late")),
                Err(WebSocketError::ConnectionClosed)
            ));
            release_wire(&wire);
            // A different retry must finish the originally queued close intent.
            ready_result(socket.close(CloseCode::GoingAway, Some("different"))).unwrap();
            let mut expected = before.clone();
            expected.extend_from_slice(&close);
            assert_eq!(wire.lock().unwrap().output, expected);
            feed(&wire, &frame(true, 8, b"\x03\xe8bye", true));
            assert_eq!(
                ready_result(socket.receive()).unwrap(),
                Message::Close(Some(CloseCode::Normal), Some("bye".into()))
            );
            assert_eq!(
                wire.lock().unwrap().output,
                expected,
                "peer close must not produce a second close frame"
            );
            assert_eq!(socket.state(), "closed");
            assert_eq!(wire.lock().unwrap().drops, 1);
            ready_result(socket.close(CloseCode::Normal, None)).unwrap();
        }
    }

    #[test]
    fn peer_close_and_its_partial_ack_survive_receive_abandonment() {
        let acknowledgement = frame(true, 8, b"\x03\xe9gone", false);
        for cut in 0..=acknowledgement.len() {
            let (mut socket, wire) = open_connection(WebSocketConfig::default());
            feed(&wire, &frame(true, 8, b"\x03\xe9gone", true));
            change_wire(&wire, |wire| {
                wire.credit = cut;
                wire.flush_ready = cut != acknowledgement.len();
            });
            assert!(poll_once(socket.receive()).is_pending());
            assert_eq!(wire.lock().unwrap().output, acknowledgement[..cut]);
            release_wire(&wire);
            if cut % 2 == 0 {
                ready_result(socket.close(CloseCode::Normal, Some("local"))).unwrap();
            } else {
                assert!(matches!(
                    ready_result(socket.send_text("late")),
                    Err(WebSocketError::ConnectionClosed)
                ));
                assert_eq!(socket.state(), "close_sent");
                assert!(!socket.is_open());
            }
            assert_eq!(
                ready_result(socket.receive()).unwrap(),
                Message::Close(Some(CloseCode::GoingAway), Some("gone".into()))
            );
            assert_eq!(wire.lock().unwrap().output, acknowledgement);
            assert_eq!(socket.state(), "closed");
            assert!(matches!(
                ready_result(socket.receive()),
                Err(WebSocketError::ConnectionClosed)
            ));
        }
    }

    fn assert_size_rejection(config: WebSocketConfig, input: &[u8], size: usize, limit: usize) {
        let (mut socket, wire) = open_connection(config);
        feed(&wire, input);
        assert!(
            matches!(ready_result(socket.receive()), Err(WebSocketError::MessageTooLarge { size: actual, limit: actual_limit }) if actual == size && actual_limit == limit)
        );
        assert_eq!(wire.lock().unwrap().consumed, input.len());
        assert_eq!(wire.lock().unwrap().output, b"\x88\x02\x03\xf1");
        assert_eq!(socket.state(), "closed");
    }

    #[test]
    fn configured_frame_and_message_limits_reject_lengths_before_payloads_arrive() {
        assert_size_rejection(
            WebSocketConfig {
                max_frame_size: 3,
                max_message_size: 16,
            },
            &[0x82, 0x84],
            4,
            3,
        );
        for opcode in [1, 2] {
            for fin in [false, true] {
                assert_size_rejection(
                    WebSocketConfig {
                        max_frame_size: 16,
                        max_message_size: 3,
                    },
                    &[(if fin { 0x80 } else { 0 }) | opcode, 0x84],
                    4,
                    3,
                );
            }
            let mut input = frame(false, opcode, b"abc", true);
            input.extend_from_slice(&[0x80, 0x81]);
            assert_size_rejection(
                WebSocketConfig {
                    max_frame_size: 16,
                    max_message_size: 3,
                },
                &input,
                4,
                3,
            );
        }
        let mut huge = vec![0x82, 0xff];
        huge.extend_from_slice(&u64::from(u32::MAX).to_be_bytes());
        assert_size_rejection(
            WebSocketConfig {
                max_frame_size: 32,
                max_message_size: 64,
            },
            &huge,
            usize::try_from(u32::MAX).unwrap(),
            32,
        );

        let (mut socket, wire) = open_connection(WebSocketConfig {
            max_frame_size: 16,
            max_message_size: 3,
        });
        let mut input = frame(false, 1, b"a", true);
        input.extend(frame(true, 9, b"alive", true));
        input.extend(frame(true, 0, b"bc", true));
        feed(&wire, &input);
        assert_eq!(
            ready_result(socket.receive()).unwrap(),
            Message::Text("abc".into())
        );
        assert_eq!(
            wire.lock().unwrap().output,
            frame(true, 10, b"alive", false),
            "control payloads do not consume the message budget"
        );
    }

    #[test]
    fn failed_control_reply_does_not_replace_the_original_receive_error() {
        for failure in [io::ErrorKind::BrokenPipe, io::ErrorKind::ConnectionReset] {
            let (mut socket, wire) = open_connection(WebSocketConfig::default());
            // Server frames must be masked on the client-to-server direction.
            feed(&wire, &[0x81, 0]);
            change_wire(&wire, |wire| wire.credit = 1);
            assert!(poll_once(socket.receive()).is_pending());
            assert_eq!(wire.lock().unwrap().output, [0x88]);
            change_wire(&wire, |wire| wire.write_error = Some(failure));
            let error = ready_result(socket.receive()).unwrap_err();
            assert!(
                matches!(error, WebSocketError::Protocol(ref message) if message.contains("masked"))
            );
            assert_eq!(socket.state(), "closed");
            assert_eq!(wire.lock().unwrap().drops, 1);
        }
    }

    #[test]
    fn test_accept_key() {
        // RFC 6455 §4.2.2 example
        let key = accept_key("dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(key, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn interrupted_handshake_send_and_flush_resume_without_replaying_bytes() {
        let expected = build_accept_response(CLIENT_KEY, None).unwrap();
        let (mut socket, wire) = connection(WebSocketConfig::default());
        change_wire(&wire, |wire| wire.credit = 5);
        assert!(poll_once(socket.accept(None)).is_pending());
        change_wire(&wire, |wire| {
            wire.write_error = Some(io::ErrorKind::Interrupted)
        });
        assert!(
            matches!(ready_result(socket.accept(None)), Err(WebSocketError::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert_eq!(socket.state(), "pending");
        assert_eq!(wire.lock().unwrap().output, expected[..5]);
        release_wire(&wire);
        ready_result(socket.accept(None)).unwrap();
        assert_eq!(wire.lock().unwrap().output, expected);

        for flush_failure in [false, true] {
            let (mut socket, wire) = open_connection(WebSocketConfig::default());
            let encoded = frame(true, 1, b"retained", false);
            change_wire(&wire, |wire| {
                wire.credit = if flush_failure { encoded.len() } else { 3 };
                wire.flush_ready = !flush_failure;
            });
            assert!(poll_once(socket.send_text("retained")).is_pending());
            let sent = wire.lock().unwrap().output.clone();
            change_wire(&wire, |wire| {
                if flush_failure {
                    wire.flush_error = Some(io::ErrorKind::Interrupted);
                } else {
                    wire.write_error = Some(io::ErrorKind::Interrupted);
                }
            });
            assert!(
                matches!(ready_result(socket.flush()), Err(WebSocketError::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
            );
            assert!(socket.is_open());
            assert_eq!(wire.lock().unwrap().output, sent);
            release_wire(&wire);
            ready_result(socket.flush()).unwrap();
            assert_eq!(wire.lock().unwrap().output, encoded);
        }
    }

    #[test]
    fn terminal_io_failure_and_unaccepted_close_release_the_transport_once() {
        for opening in [false, true] {
            for flushing in [false, true] {
                let (mut socket, wire) = if opening {
                    connection(WebSocketConfig::default())
                } else {
                    open_connection(WebSocketConfig::default())
                };
                change_wire(&wire, |wire| {
                    if flushing {
                        wire.flush_error = Some(io::ErrorKind::BrokenPipe);
                    } else {
                        wire.write_error = Some(io::ErrorKind::ConnectionReset);
                    }
                });
                let error = if opening {
                    ready_result(socket.accept(None)).unwrap_err()
                } else {
                    ready_result(socket.send_text("failed")).unwrap_err()
                };
                assert!(matches!(error, WebSocketError::Io(_)));
                assert_eq!(socket.state(), "closed");
                assert_eq!(wire.lock().unwrap().drops, 1);
                let sent = wire.lock().unwrap().output.clone();
                assert!(matches!(
                    ready_result(socket.flush()),
                    Err(WebSocketError::ConnectionClosed)
                ));
                assert!(matches!(
                    ready_result(socket.send_bytes(b"late")),
                    Err(WebSocketError::ConnectionClosed)
                ));
                assert!(matches!(
                    ready_result(socket.receive()),
                    Err(WebSocketError::ConnectionClosed)
                ));
                ready_result(socket.close(CloseCode::Normal, None)).unwrap();
                drop(socket);
                assert_eq!(wire.lock().unwrap().drops, 1);
                assert_eq!(wire.lock().unwrap().output, sent);
            }
        }
        let (mut socket, wire) = connection(WebSocketConfig::default());
        ready_result(socket.close(CloseCode::Normal, None)).unwrap();
        assert_eq!(socket.state(), "closed");
        assert_eq!(wire.lock().unwrap().drops, 1);
        assert!(wire.lock().unwrap().output.is_empty());
    }

    #[test]
    fn interrupted_receive_keeps_fragment_state_and_observes_current_context() {
        let (mut socket, wire) = open_connection(WebSocketConfig::default());
        feed(&wire, &frame(false, 1, b"before ", true));
        assert!(poll_once(socket.receive()).is_pending());
        change_wire(&wire, |wire| {
            wire.read_error = Some(io::ErrorKind::Interrupted)
        });
        assert!(
            matches!(ready_result(socket.receive()), Err(WebSocketError::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        feed(&wire, &frame(true, 0, b"after", true));
        let consumed = wire.lock().unwrap().consumed;
        let cx = asupersync::Cx::for_testing();
        cx.cancel_fast(asupersync::types::CancelKind::User);
        {
            let _current = asupersync::Cx::set_current(Some(cx));
            assert!(
                matches!(ready_result(socket.receive()), Err(WebSocketError::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
            );
        }
        assert_eq!(wire.lock().unwrap().consumed, consumed);
        assert!(socket.is_open());
        assert_eq!(
            ready_result(socket.receive()).unwrap(),
            Message::Text("before after".into())
        );
    }

    #[test]
    fn cooperative_handshake_and_control_bursts_resume_at_the_same_progress() {
        let (mut socket, wire) = connection(WebSocketConfig::default());
        change_wire(&wire, |wire| wire.max_write = 1);
        assert!(poll_once(socket.accept(None)).is_pending());
        assert_eq!(wire.lock().unwrap().output.len(), 32);
        change_wire(&wire, |wire| wire.max_write = usize::MAX);
        ready_result(socket.accept(None)).unwrap();
        assert_eq!(
            wire.lock().unwrap().output,
            build_accept_response(CLIENT_KEY, None).unwrap()
        );
        wire.lock().unwrap().output.clear();

        let mut input = frame(true, 10, b"", true).repeat(256);
        input.extend(frame(true, 1, b"after burst", true));
        feed(&wire, &input);
        assert!(
            poll_once(socket.receive()).is_pending(),
            "a ready control flood must yield"
        );
        for _ in 0..32 {
            if let Poll::Ready(result) = poll_once(socket.receive()) {
                assert_eq!(result.unwrap(), Message::Text("after burst".into()));
                assert!(wire.lock().unwrap().output.is_empty());
                return;
            }
        }
        panic!("bounded control burst did not finish");
    }

    #[test]
    fn test_close_code_roundtrip() {
        let codes = [
            CloseCode::Normal,
            CloseCode::GoingAway,
            CloseCode::ProtocolError,
            CloseCode::UnsupportedData,
            CloseCode::InvalidPayload,
            CloseCode::PolicyViolation,
            CloseCode::MessageTooBig,
            CloseCode::MandatoryExtension,
            CloseCode::InternalError,
            CloseCode::ServiceRestart,
            CloseCode::TryAgainLater,
            CloseCode::BadGateway,
            CloseCode::Application(3000),
            CloseCode::Application(4000),
            CloseCode::Application(4999),
        ];
        for code in codes {
            assert_eq!(CloseCode::from_u16(code.to_u16()), code);
        }
    }

    #[test]
    fn test_opcode_roundtrip() {
        let opcodes = [
            Opcode::Continuation,
            Opcode::Text,
            Opcode::Binary,
            Opcode::Close,
            Opcode::Ping,
            Opcode::Pong,
        ];
        for op in opcodes {
            assert_eq!(Opcode::from_u8(op.to_u8()).unwrap(), op);
        }
    }

    #[test]
    fn test_opcode_unknown() {
        assert!(Opcode::from_u8(0x03).is_none());
        assert!(Opcode::from_u8(0x07).is_none());
    }

    #[test]
    fn test_opcode_is_control() {
        assert!(!Opcode::Continuation.is_control());
        assert!(!Opcode::Text.is_control());
        assert!(!Opcode::Binary.is_control());
        assert!(Opcode::Close.is_control());
        assert!(Opcode::Ping.is_control());
        assert!(Opcode::Pong.is_control());
    }

    #[test]
    fn test_build_accept_response_basic() {
        let resp = build_accept_response("dGhlIHNhbXBsZSBub25jZQ==", None)
            .expect("response build should succeed");
        let resp_str = String::from_utf8(resp).unwrap();
        assert!(resp_str.starts_with("HTTP/1.1 101 Switching Protocols\r\n"));
        assert!(resp_str.contains("Upgrade: websocket\r\n"));
        assert!(resp_str.contains("Connection: Upgrade\r\n"));
        assert!(resp_str.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"));
        assert!(resp_str.ends_with("\r\n\r\n"));
    }

    #[test]
    fn test_build_accept_response_with_subprotocol() {
        let resp = build_accept_response("dGhlIHNhbXBsZSBub25jZQ==", Some("graphql-ws"))
            .expect("response build should succeed");
        let resp_str = String::from_utf8(resp).unwrap();
        assert!(resp_str.contains("Sec-WebSocket-Protocol: graphql-ws\r\n"));
    }

    #[test]
    fn test_build_accept_response_rejects_invalid_subprotocol_token() {
        let err =
            build_accept_response("dGhlIHNhbXBsZSBub25jZQ==", Some("graphql-ws\r\nX-Evil: 1"))
                .expect_err("invalid subprotocol token must fail");
        assert!(matches!(err, WebSocketError::HandshakeFailed(_)));
        assert!(
            err.to_string()
                .contains("invalid Sec-WebSocket-Protocol token")
        );
    }

    #[test]
    fn test_validate_upgrade_request_valid() {
        let headers = vec![
            ("Upgrade".into(), b"websocket".to_vec()),
            ("Connection".into(), b"upgrade".to_vec()),
            (
                "Sec-WebSocket-Key".into(),
                b"dGhlIHNhbXBsZSBub25jZQ==".to_vec(),
            ),
            ("Sec-WebSocket-Version".into(), b"13".to_vec()),
        ];
        let result = validate_upgrade_request("GET", &headers);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "dGhlIHNhbXBsZSBub25jZQ==");
    }

    #[test]
    fn upgrade_combines_token_lists_and_rejects_repeated_singletons() {
        let mut headers = vec![
            ("Upgrade".into(), b"h2c".to_vec()),
            ("Upgrade".into(), b"websocket".to_vec()),
            ("Connection".into(), b"Keep-Alive".to_vec()),
            ("connection".into(), b"Upgrade".to_vec()),
            (
                "Sec-WebSocket-Key".into(),
                b"dGhlIHNhbXBsZSBub25jZQ==".to_vec(),
            ),
            ("Sec-WebSocket-Version".into(), b"13".to_vec()),
        ];
        assert!(validate_upgrade_request("GET", &headers).is_ok());
        for index in [4, 5] {
            headers.push(headers[index].clone());
            assert!(validate_upgrade_request("GET", &headers).is_err());
            headers.pop();
        }
    }

    #[test]
    fn test_validate_upgrade_request_wrong_method() {
        let headers = vec![
            ("Upgrade".into(), b"websocket".to_vec()),
            ("Connection".into(), b"upgrade".to_vec()),
            (
                "Sec-WebSocket-Key".into(),
                b"dGhlIHNhbXBsZSBub25jZQ==".to_vec(),
            ),
            ("Sec-WebSocket-Version".into(), b"13".to_vec()),
        ];
        assert!(validate_upgrade_request("POST", &headers).is_err());
    }

    #[test]
    fn test_validate_upgrade_request_missing_upgrade() {
        let headers = vec![
            ("Connection".into(), b"upgrade".to_vec()),
            (
                "Sec-WebSocket-Key".into(),
                b"dGhlIHNhbXBsZSBub25jZQ==".to_vec(),
            ),
            ("Sec-WebSocket-Version".into(), b"13".to_vec()),
        ];
        assert!(validate_upgrade_request("GET", &headers).is_err());
    }

    #[test]
    fn test_validate_upgrade_request_wrong_version() {
        let headers = vec![
            ("Upgrade".into(), b"websocket".to_vec()),
            ("Connection".into(), b"upgrade".to_vec()),
            (
                "Sec-WebSocket-Key".into(),
                b"dGhlIHNhbXBsZSBub25jZQ==".to_vec(),
            ),
            ("Sec-WebSocket-Version".into(), b"8".to_vec()),
        ];
        assert!(validate_upgrade_request("GET", &headers).is_err());
    }

    #[test]
    fn test_validate_upgrade_request_invalid_key_base64() {
        let headers = vec![
            ("Upgrade".into(), b"websocket".to_vec()),
            ("Connection".into(), b"upgrade".to_vec()),
            ("Sec-WebSocket-Key".into(), b"not-base64".to_vec()),
            ("Sec-WebSocket-Version".into(), b"13".to_vec()),
        ];
        assert!(validate_upgrade_request("GET", &headers).is_err());
    }

    #[test]
    fn test_validate_upgrade_request_invalid_key_length() {
        let headers = vec![
            ("Upgrade".into(), b"websocket".to_vec()),
            ("Connection".into(), b"upgrade".to_vec()),
            ("Sec-WebSocket-Key".into(), b"Zm9v".to_vec()),
            ("Sec-WebSocket-Version".into(), b"13".to_vec()),
        ];
        assert!(validate_upgrade_request("GET", &headers).is_err());
    }

    #[test]
    fn test_close_payload_roundtrip() {
        let payload = build_close_payload(CloseCode::Normal, Some("goodbye")).unwrap();
        let (code, reason) = parse_close_payload(&payload).unwrap();
        assert_eq!(code, Some(CloseCode::Normal));
        assert_eq!(reason, Some("goodbye".into()));
    }

    #[test]
    fn test_close_payload_no_reason() {
        let payload = build_close_payload(CloseCode::GoingAway, None).unwrap();
        let (code, reason) = parse_close_payload(&payload).unwrap();
        assert_eq!(code, Some(CloseCode::GoingAway));
        assert_eq!(reason, None);
    }

    #[test]
    fn test_close_payload_empty() {
        let (code, reason) = parse_close_payload(&[]).unwrap();
        assert_eq!(code, None);
        assert_eq!(reason, None);
    }

    #[test]
    fn test_close_payload_len_one_is_invalid() {
        let err = parse_close_payload(&[0x03]).expect_err("len=1 close payload must fail");
        assert!(matches!(err, WebSocketError::Protocol(_)));
    }

    #[test]
    fn test_close_payload_invalid_code_is_rejected() {
        let err = parse_close_payload(&[0x03, 0xEE]).expect_err("1006 must be rejected");
        assert!(matches!(err, WebSocketError::Protocol(_)));
    }

    #[test]
    fn test_build_close_payload_rejects_unsendable_code() {
        let err = build_close_payload(CloseCode::NoStatusReceived, None)
            .expect_err("1005 must not be sent");
        assert!(matches!(err, WebSocketError::Protocol(_)));
    }

    #[test]
    fn test_build_close_payload_truncates_on_utf8_boundary() {
        let reason = "é".repeat(100); // 200 bytes UTF-8.
        let payload = build_close_payload(CloseCode::Normal, Some(&reason)).unwrap();
        assert!(payload.len() <= 125);
        let parsed =
            std::str::from_utf8(&payload[2..]).expect("reason bytes must stay valid UTF-8");
        assert!(!parsed.is_empty());
    }

    #[test]
    fn test_message_equality() {
        assert_eq!(Message::Text("hello".into()), Message::Text("hello".into()));
        assert_eq!(
            Message::Binary(vec![1, 2, 3]),
            Message::Binary(vec![1, 2, 3])
        );
        assert_ne!(
            Message::Text("hello".into()),
            Message::Binary(b"hello".to_vec())
        );
    }

    #[test]
    fn test_websocket_config_default() {
        let config = WebSocketConfig::default();
        assert_eq!(config.max_frame_size, DEFAULT_MAX_FRAME_SIZE);
        assert_eq!(config.max_message_size, DEFAULT_MAX_MESSAGE_SIZE);
    }
}
