//! Request-timeout enforcement tests (mea-ym5r5).
//!
//! The server must answer 504 at the configured request deadline by racing the
//! handler future against the deadline — not by letting the handler run to
//! completion and substituting 504 afterwards. A handler that never completes
//! must still produce a 504 at the deadline, the abandoned request's
//! connection must close, and in-budget handlers must be untouched. The server
//! must also publish the deadline on `RequestContext` so middleware with
//! externally visible side effects can refuse to publish abandoned responses.

use asupersync::runtime::{RuntimeBuilder, reactor::create_reactor};
use asupersync::{Cx, Time};
use fastapi_core::{App, FromRequest, Request, RequestContext, Response, ResponseBody, StatusCode};
use fastapi_http::{ServerConfig, TcpServer};
use std::io::Read;
use std::io::Write as _;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

mod ndjson_streaming {
    use super::*;
    use asupersync::signal::ShutdownController;
    use asupersync::stream::Stream;
    use fastapi_core::{IntoResponse, NdjsonResponse, StreamError};
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::net::Shutdown;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    // Empty maps serialize normally; a sequence key fails after the JSON map
    // prefix has been written into the per-record serialization buffer.
    type Record = BTreeMap<Vec<u8>, u8>;
    type Events = Arc<Mutex<Vec<&'static str>>>;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Mode {
        Success,
        Serialization,
        Source,
        Cancellation,
    }

    struct Source {
        step: u8,
        ready: Pin<Box<dyn Future<Output = ()> + Send>>,
        mode: Mode,
        events: Events,
    }

    impl Stream for Source {
        type Item = Result<Record, StreamError>;

        fn poll_next(mut self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match self.step {
                0 => {
                    self.step = 1;
                    self.events.lock().unwrap().push("first");
                    Poll::Ready(Some(Ok(Record::new())))
                }
                1 => {
                    std::task::ready!(self.ready.as_mut().poll(task));
                    self.step = 2;
                    self.events.lock().unwrap().push("second");
                    Poll::Ready(Some(match self.mode {
                        Mode::Success => Ok(Record::new()),
                        Mode::Serialization => Ok(BTreeMap::from([(vec![1, 2], 3)])),
                        Mode::Source => Err(StreamError::Io(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "query interrupted",
                        ))),
                        Mode::Cancellation => Err(StreamError::Cancelled),
                    }))
                }
                _ => {
                    assert_eq!(
                        self.mode,
                        Mode::Success,
                        "failed producer must never be polled again"
                    );
                    self.events.lock().unwrap().push("eof");
                    Poll::Ready(None)
                }
            }
        }
    }

    impl Drop for Source {
        fn drop(&mut self) {
            self.events.lock().unwrap().push("drop");
        }
    }

    struct Fixture {
        server: Arc<TcpServer>,
        addr: SocketAddr,
        thread: Option<std::thread::JoinHandle<()>>,
        gate: Arc<ShutdownController>,
        events: Events,
        cleaned: mpsc::Receiver<()>,
    }

    impl Fixture {
        fn spawn(mode: Mode, handler_mode: bool) -> Self {
            let gate = Arc::new(ShutdownController::new());
            let handler_gate = Arc::clone(&gate);
            let events = Arc::new(Mutex::new(Vec::new()));
            let handler_events = Arc::clone(&events);
            let (cleaned_tx, cleaned) = mpsc::channel();
            let app = App::builder()
                .get(
                    "/records",
                    move |ctx: &RequestContext, request: &mut Request| {
                        let cleanup_events = Arc::clone(&handler_events);
                        let cleaned_tx = cleaned_tx.clone();
                        ctx.cleanup_stack().push(Box::new(move || {
                            Box::pin(async move {
                                let mut events = cleanup_events.lock().unwrap();
                                assert!(
                                    events.contains(&"drop"),
                                    "producer must drop before cleanup"
                                );
                                assert!(!events.contains(&"cleanup"));
                                events.push("cleanup");
                                cleaned_tx.send(()).unwrap();
                            })
                        }));
                        let background_events = Arc::clone(&handler_events);
                        let background = fastapi_core::BackgroundTasks::new();
                        background
                            .add(move || background_events.lock().unwrap().push("background"));
                        request.insert_extension(background);
                        let gate = Arc::clone(&handler_gate);
                        let source = Source {
                            step: 0,
                            ready: Box::pin(async move { gate.subscribe().wait().await }),
                            mode,
                            events: Arc::clone(&handler_events),
                        };
                        std::future::ready(
                            NdjsonResponse::try_new(source)
                                .into_response_with_context(ctx, request),
                        )
                    },
                )
                .get("/health", |_, _| async {
                    Response::ok().body_text("healthy")
                })
                .build();
            let config = ServerConfig::new("127.0.0.1:0")
                .with_request_timeout_secs(5)
                .with_drain_timeout(Duration::from_millis(200));
            let (server, addr, thread) = spawn_configured_cleanup_server(app, handler_mode, config);
            Self {
                server,
                addr,
                thread: Some(thread),
                gate,
                events,
                cleaned,
            }
        }

        fn connect(&self) -> TcpStream {
            let client = TcpStream::connect(self.addr).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client
        }

        fn cleanup(&self, mode: Mode) {
            self.cleaned
                .recv_timeout(Duration::from_secs(5))
                .expect("bounded NDJSON cleanup");
            let expected: &[&str] = if mode == Mode::Success {
                &["first", "second", "eof", "drop", "background", "cleanup"]
            } else {
                &["first", "second", "drop", "cleanup"]
            };
            assert_eq!(self.events.lock().unwrap().as_slice(), expected);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.shutdown();
            self.gate.shutdown();
            drop(TcpStream::connect(self.addr));
            if let Some(thread) = self.thread.take() {
                let result = thread.join();
                if !std::thread::panicking() {
                    result.expect("NDJSON server join");
                }
            }
        }
    }

    fn read_chunk(client: &mut TcpStream) -> Vec<u8> {
        let mut line = Vec::new();
        while !line.ends_with(b"\r\n") {
            let mut byte = [0];
            client.read_exact(&mut byte).unwrap();
            line.push(byte[0]);
            assert!(line.len() < 32);
        }
        let len = usize::from_str_radix(std::str::from_utf8(&line[..line.len() - 2]).unwrap(), 16)
            .unwrap();
        assert!(len < 8192);
        let mut bytes = vec![0; len];
        client.read_exact(&mut bytes).unwrap();
        let mut delimiter = [0; 2];
        client.read_exact(&mut delimiter).unwrap();
        assert_eq!(&delimiter, b"\r\n");
        bytes
    }

    #[test]
    fn http1_ndjson_streams_before_eof_and_late_failures_never_complete_successfully() {
        for handler_mode in [false, true] {
            for mode in [
                Mode::Success,
                Mode::Serialization,
                Mode::Source,
                Mode::Cancellation,
            ] {
                let fixture = Fixture::spawn(mode, handler_mode);
                let mut client = fixture.connect();
                client
                    .write_all(
                        b"GET /records HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    client.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                    assert!(head.len() < 8192);
                }
                let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
                assert!(head.starts_with("http/1.1 200 "));
                assert!(head.contains("\r\ncontent-type: application/x-ndjson\r\n"));
                assert_eq!(read_chunk(&mut client), b"{}\n");
                assert_eq!(fixture.events.lock().unwrap().as_slice(), ["first"]);
                fixture.gate.shutdown();
                if mode == Mode::Success {
                    assert_eq!(read_chunk(&mut client), b"{}\n");
                    assert!(
                        read_chunk(&mut client).is_empty(),
                        "successful EOF must terminate HTTP/1 chunks"
                    );
                }
                let mut tail = Vec::new();
                match client.read_to_end(&mut tail) {
                    Ok(_) => {}
                    Err(error)
                        if error.kind() == std::io::ErrorKind::ConnectionReset
                            && mode != Mode::Success => {}
                    Err(error) => panic!("response must actually close, not time out: {error}"),
                }
                assert!(
                    tail.is_empty(),
                    "failed record/error object/success terminator must not appear: {tail:?}"
                );
                fixture.cleanup(mode);
            }
        }
    }

    fn write_frame(client: &mut TcpStream, kind: u8, flags: u8, id: u32, body: &[u8]) {
        let length = u32::try_from(body.len()).unwrap().to_be_bytes();
        client.write_all(&length[1..]).unwrap();
        client.write_all(&[kind, flags]).unwrap();
        client.write_all(&id.to_be_bytes()).unwrap();
        client.write_all(body).unwrap();
    }

    fn read_frame(client: &mut TcpStream) -> (u8, u8, u32, Vec<u8>) {
        let mut header = [0; 9];
        client.read_exact(&mut header).unwrap();
        let length = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
        assert!(length <= 16_384);
        let mut body = vec![0; length];
        client.read_exact(&mut body).unwrap();
        (
            header[3],
            header[4],
            u32::from_be_bytes(header[5..9].try_into().unwrap()) & 0x7fff_ffff,
            body,
        )
    }

    fn get(client: &mut TcpStream, id: u32, path: &str) {
        let mut block = Vec::new();
        for (name, value) in [
            (":method", "GET"),
            (":path", path),
            (":scheme", "http"),
            (":authority", "localhost"),
        ] {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut block,
                name.as_bytes(),
                value.as_bytes(),
            );
        }
        write_frame(client, 0x1, 0x5, id, &block);
    }

    #[test]
    fn http2_ndjson_late_failures_reset_only_the_response_and_preserve_connection_reuse() {
        for handler_mode in [false, true] {
            for mode in [
                Mode::Success,
                Mode::Serialization,
                Mode::Source,
                Mode::Cancellation,
            ] {
                let fixture = Fixture::spawn(mode, handler_mode);
                let mut client = fixture.connect();
                client
                    .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
                    .unwrap();
                write_frame(&mut client, 0x4, 0, 0, &[]);
                get(&mut client, 1, "/records");
                let mut decoder = fastapi_http::http2::HpackDecoder::new();
                let mut got_headers = false;
                let mut got_first = false;
                for _ in 0..8 {
                    let (kind, flags, id, bytes) = read_frame(&mut client);
                    match kind {
                        0x4 if flags & 1 == 0 => write_frame(&mut client, 0x4, 1, 0, &[]),
                        0x4 => {}
                        0x1 => {
                            assert_eq!((id, flags & 0x5), (1, 0x4));
                            let fields = decoder.decode(&bytes).unwrap();
                            assert!(fields.contains(&(
                                b"content-type".to_vec(),
                                b"application/x-ndjson".to_vec()
                            )));
                            got_headers = true;
                        }
                        0x0 => {
                            assert_eq!((id, flags & 1), (1, 0));
                            assert_eq!(bytes, b"{}\n");
                            got_first = true;
                            break;
                        }
                        _ => panic!("unexpected NDJSON frame {kind}"),
                    }
                }
                assert!(
                    got_headers && got_first,
                    "first record must arrive while producer is still pending"
                );
                assert_eq!(fixture.events.lock().unwrap().as_slice(), ["first"]);
                fixture.gate.shutdown();
                let mut tail = Vec::new();
                let mut ended = false;
                for _ in 0..8 {
                    let (kind, flags, id, bytes) = read_frame(&mut client);
                    assert_eq!(id, 1);
                    if mode == Mode::Success {
                        assert_eq!(kind, 0x0);
                        tail.extend_from_slice(&bytes);
                        if flags & 1 != 0 {
                            ended = true;
                            break;
                        }
                    } else {
                        assert_eq!(
                            kind, 0x3,
                            "failure must reset, never emit a record or END_STREAM"
                        );
                        let code = u32::from_be_bytes(bytes.try_into().unwrap());
                        assert_eq!(code, if mode == Mode::Cancellation { 8 } else { 2 });
                        ended = true;
                        break;
                    }
                }
                assert!(ended);
                assert_eq!(
                    tail.as_slice(),
                    if mode == Mode::Success {
                        b"{}\n".as_slice()
                    } else {
                        b"".as_slice()
                    }
                );
                fixture.cleanup(mode);

                get(&mut client, 3, "/health");
                let mut health = Vec::new();
                let mut complete = false;
                for _ in 0..8 {
                    let (kind, flags, id, bytes) = read_frame(&mut client);
                    assert_eq!(id, 3, "failed stream must leave later requests usable");
                    match kind {
                        0x1 => {
                            let fields = decoder.decode(&bytes).unwrap();
                            assert!(fields.contains(&(b":status".to_vec(), b"200".to_vec())));
                        }
                        0x0 => health.extend_from_slice(&bytes),
                        _ => panic!("unexpected health response frame {kind}"),
                    }
                    if flags & 1 != 0 {
                        complete = true;
                        break;
                    }
                }
                assert!(complete);
                assert_eq!(health, b"healthy");
                client.shutdown(Shutdown::Both).unwrap();
            }
        }
    }
}

mod server_sent_events {
    use super::*;
    use asupersync::signal::ShutdownController;
    use asupersync::stream::Stream;
    use fastapi_core::{IntoResponse, SseConfig, SseEvent, SseResponse};
    use std::future::Future;
    use std::net::Shutdown;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    const HEARTBEAT: &[u8] = b": wire\n: data: hidden\n\n";
    const EVENT: &[u8] = b"event: update\nid: final\ndata: one\ndata: two\ndata: \n\n";
    type Events = Arc<Mutex<Vec<&'static str>>>;

    struct Source {
        ready: Pin<Box<dyn Future<Output = ()> + Send>>,
        sent: bool,
        events: Events,
    }

    impl Stream for Source {
        type Item = SseEvent;

        fn poll_next(mut self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<SseEvent>> {
            if self.sent {
                return Poll::Ready(None);
            }
            std::task::ready!(self.ready.as_mut().poll(task));
            self.sent = true;
            self.events.lock().unwrap().push("event");
            Poll::Ready(Some(
                SseEvent::new("one\r\ntwo\n")
                    .event_type("update")
                    .id("final"),
            ))
        }
    }

    impl Drop for Source {
        fn drop(&mut self) {
            self.events.lock().unwrap().push("producer dropped");
        }
    }

    struct Fixture {
        server: Arc<TcpServer>,
        addr: SocketAddr,
        thread: Option<std::thread::JoinHandle<()>>,
        gate: Arc<ShutdownController>,
        events: Events,
        cleaned: mpsc::Receiver<()>,
    }

    impl Fixture {
        fn spawn(handler_mode: bool) -> Self {
            let gate = Arc::new(ShutdownController::new());
            let handler_gate = Arc::clone(&gate);
            let events = Arc::new(Mutex::new(Vec::new()));
            let handler_events = Arc::clone(&events);
            let (cleaned_tx, cleaned) = mpsc::channel();
            let app = App::builder()
                .get(
                    "/events",
                    move |ctx: &RequestContext, request: &mut Request| {
                        let cleanup_events = Arc::clone(&handler_events);
                        let cleaned_tx = cleaned_tx.clone();
                        ctx.cleanup_stack().push(Box::new(move || {
                            Box::pin(async move {
                                let mut events = cleanup_events.lock().unwrap();
                                assert!(events.contains(&"producer dropped"));
                                assert!(!events.contains(&"cleanup"));
                                events.push("cleanup");
                                cleaned_tx.send(()).unwrap();
                            })
                        }));
                        let background_events = Arc::clone(&handler_events);
                        let background = fastapi_core::BackgroundTasks::new();
                        background
                            .add(move || background_events.lock().unwrap().push("background"));
                        request.insert_extension(background);
                        let gate = Arc::clone(&handler_gate);
                        let source = Source {
                            ready: Box::pin(async move { gate.subscribe().wait().await }),
                            sent: false,
                            events: Arc::clone(&handler_events),
                        };
                        std::future::ready(
                            SseResponse::with_config(
                                source,
                                SseConfig::new()
                                    .keep_alive_secs(1)
                                    .keep_alive_comment("wire\rdata: hidden"),
                            )
                            .into_response_with_context(ctx, request),
                        )
                    },
                )
                .build();
            let config = ServerConfig::new("127.0.0.1:0")
                .with_request_timeout_secs(5)
                .with_response_write_timeout(Duration::from_millis(100))
                .with_drain_timeout(Duration::from_millis(200));
            let (server, addr, thread) = spawn_configured_cleanup_server(app, handler_mode, config);
            Self {
                server,
                addr,
                thread: Some(thread),
                gate,
                events,
                cleaned,
            }
        }

        fn connect(&self) -> TcpStream {
            let client = TcpStream::connect(self.addr).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client
        }

        fn http1(&self) -> TcpStream {
            let mut client = self.connect();
            client
                .write_all(b"GET /events HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                client.read_exact(&mut byte).unwrap();
                header.push(byte[0]);
                assert!(header.len() < 8192);
            }
            let header = String::from_utf8(header).unwrap().to_ascii_lowercase();
            assert!(header.starts_with("http/1.1 200 "));
            assert!(header.contains("\r\ncontent-type: text/event-stream\r\n"));
            assert!(header.contains("\r\ntransfer-encoding: chunked\r\n"));
            client
        }

        fn cleanup(&self, success: bool) {
            self.cleaned
                .recv_timeout(Duration::from_secs(5))
                .expect("bounded SSE cleanup");
            let events = self.events.lock().unwrap();
            for once in ["producer dropped", "cleanup"] {
                assert_eq!(events.iter().filter(|event| **event == once).count(), 1);
            }
            assert_eq!(events.contains(&"event"), success);
            assert_eq!(events.contains(&"background"), success);
            let position = |event| events.iter().position(|seen| *seen == event).unwrap();
            assert!(position("producer dropped") < position("cleanup"));
            if success {
                assert!(position("event") < position("producer dropped"));
                assert!(position("producer dropped") < position("background"));
                assert!(position("background") < position("cleanup"));
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.shutdown();
            self.gate.shutdown();
            drop(TcpStream::connect(self.addr));
            if let Some(thread) = self.thread.take() {
                let result = thread.join();
                if !std::thread::panicking() {
                    result.expect("SSE server join");
                }
            }
        }
    }

    fn read_chunk(client: &mut TcpStream) -> Vec<u8> {
        let mut line = Vec::new();
        while !line.ends_with(b"\r\n") {
            let mut byte = [0];
            client.read_exact(&mut byte).unwrap();
            line.push(byte[0]);
            assert!(line.len() < 32);
        }
        let len = usize::from_str_radix(std::str::from_utf8(&line[..line.len() - 2]).unwrap(), 16)
            .unwrap();
        assert!(len < 8192);
        let mut chunk = vec![0; len];
        client.read_exact(&mut chunk).unwrap();
        let mut crlf = [0; 2];
        client.read_exact(&mut crlf).unwrap();
        assert_eq!(&crlf, b"\r\n");
        chunk
    }

    #[test]
    fn http1_sse_heartbeat_survives_write_idle_and_peer_send_half_close() {
        for handler_mode in [false, true] {
            let fixture = Fixture::spawn(handler_mode);
            let mut client = fixture.http1();
            client.shutdown(Shutdown::Write).unwrap();
            assert_eq!(read_chunk(&mut client), HEARTBEAT);
            assert!(matches!(
                fixture.cleaned.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            fixture.gate.shutdown();
            let mut event = read_chunk(&mut client);
            for _ in 0..3 {
                if event != HEARTBEAT {
                    break;
                }
                event = read_chunk(&mut client);
            }
            assert_eq!(event, EVENT);
            assert!(
                read_chunk(&mut client).is_empty(),
                "EOF ends chunked response successfully"
            );
            fixture.cleanup(true);
        }
    }

    #[test]
    fn http1_sse_heartbeat_detects_disconnected_quiet_client_and_releases_producer() {
        for handler_mode in [false, true] {
            let fixture = Fixture::spawn(handler_mode);
            let mut client = fixture.http1();
            assert_eq!(read_chunk(&mut client), HEARTBEAT);
            client.shutdown(Shutdown::Both).unwrap();
            drop(client);
            fixture.cleanup(false);
        }
    }

    fn write_frame(client: &mut TcpStream, kind: u8, flags: u8, id: u32, body: &[u8]) {
        let length = u32::try_from(body.len()).unwrap().to_be_bytes();
        client.write_all(&length[1..]).unwrap();
        client.write_all(&[kind, flags]).unwrap();
        client.write_all(&id.to_be_bytes()).unwrap();
        client.write_all(body).unwrap();
    }

    fn read_frame(client: &mut TcpStream) -> (u8, u8, u32, Vec<u8>) {
        let mut header = [0; 9];
        client.read_exact(&mut header).unwrap();
        let length = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
        assert!(length <= 16_384);
        let mut body = vec![0; length];
        client.read_exact(&mut body).unwrap();
        let id = u32::from_be_bytes(header[5..9].try_into().unwrap()) & 0x7fff_ffff;
        (header[3], header[4], id, body)
    }

    #[test]
    fn http2_sse_heartbeat_eof_and_stream_reset_preserve_body_ownership() {
        for reset in [false, true] {
            let fixture = Fixture::spawn(false);
            let mut client = fixture.connect();
            client
                .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
                .unwrap();
            write_frame(&mut client, 0x4, 0, 0, &[]);
            let mut headers = Vec::new();
            for (name, value) in [
                (":method", "GET"),
                (":path", "/events"),
                (":scheme", "http"),
                (":authority", "localhost"),
            ] {
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut headers,
                    name.as_bytes(),
                    value.as_bytes(),
                );
            }
            write_frame(&mut client, 0x1, 0x5, 1, &headers);
            let mut saw_headers = false;
            let mut saw_heartbeat = false;
            for _ in 0..8 {
                let (kind, flags, id, payload) = read_frame(&mut client);
                match kind {
                    0x4 if flags & 1 == 0 => write_frame(&mut client, 0x4, 1, 0, &[]),
                    0x1 => {
                        assert_eq!((id, flags & 0x5), (1, 0x4));
                        let fields = fastapi_http::http2::HpackDecoder::new()
                            .decode(&payload)
                            .unwrap();
                        assert!(
                            fields.contains(&(
                                b"content-type".to_vec(),
                                b"text/event-stream".to_vec()
                            ))
                        );
                        assert!(!fields.iter().any(|(name, _)| name == b"connection"));
                        saw_headers = true;
                    }
                    0x0 => {
                        assert_eq!((id, flags & 1), (1, 0));
                        assert_eq!(payload, HEARTBEAT);
                        saw_heartbeat = true;
                        break;
                    }
                    0x4 => {}
                    _ => panic!("unexpected SSE HTTP/2 frame {kind}"),
                }
            }
            assert!(saw_headers && saw_heartbeat);
            if reset {
                write_frame(&mut client, 0x3, 0, 1, &8_u32.to_be_bytes());
                fixture.cleanup(false);
                write_frame(&mut client, 0x6, 0, 0, b"still-up");
                let mut acknowledged = false;
                for _ in 0..8 {
                    let (kind, flags, id, payload) = read_frame(&mut client);
                    if kind == 0x6 {
                        assert_eq!((flags, id), (1, 0));
                        assert_eq!(payload, b"still-up");
                        acknowledged = true;
                        break;
                    }
                    assert_eq!(
                        (kind, id),
                        (0x0, 1),
                        "only already queued stream data may precede PING"
                    );
                }
                assert!(
                    acknowledged,
                    "reset must leave sibling connection traffic usable"
                );
            } else {
                fixture.gate.shutdown();
                let mut body = Vec::new();
                let mut ended = false;
                for _ in 0..8 {
                    let (kind, flags, id, payload) = read_frame(&mut client);
                    assert_eq!((kind, id), (0x0, 1));
                    if payload != HEARTBEAT {
                        body.extend_from_slice(&payload);
                    }
                    if flags & 1 != 0 {
                        ended = true;
                        break;
                    }
                }
                assert!(ended, "finite SSE source must end the HTTP/2 stream");
                assert_eq!(body, EVENT);
                fixture.cleanup(true);
            }
            client.shutdown(Shutdown::Both).unwrap();
        }
    }
}

mod response_output_idle {
    use super::*;
    use asupersync::signal::ShutdownController;
    use asupersync::stream::Stream;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    const RESPONSE_BYTES: usize = 32 * 1024 * 1024;
    type Events = Arc<Mutex<Vec<&'static str>>>;

    struct Producer {
        ready: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
        sent: bool,
        quiet: bool,
        events: Events,
    }

    impl Stream for Producer {
        type Item = Vec<u8>;

        fn poll_next(mut self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<Vec<u8>>> {
            if self.sent {
                return Poll::Ready(None);
            }
            if let Some(ready) = &mut self.ready {
                std::task::ready!(ready.as_mut().poll(task));
            }
            self.sent = true;
            self.events.lock().unwrap().push("body");
            Poll::Ready(Some(if self.quiet {
                b"resumed".to_vec()
            } else {
                vec![0xa5; RESPONSE_BYTES]
            }))
        }
    }

    impl Drop for Producer {
        fn drop(&mut self) {
            self.events.lock().unwrap().push("producer dropped");
        }
    }

    struct Fixture {
        server: Arc<TcpServer>,
        addr: SocketAddr,
        thread: Option<std::thread::JoinHandle<()>>,
        gate: Arc<ShutdownController>,
        events: Events,
        cleaned: mpsc::Receiver<()>,
    }

    impl Fixture {
        fn spawn(handler_mode: bool, quiet: bool, timeout: Duration) -> Self {
            let gate = Arc::new(ShutdownController::new());
            let events = Arc::new(Mutex::new(Vec::new()));
            let handler_gate = Arc::clone(&gate);
            let handler_events = Arc::clone(&events);
            let (cleaned_tx, cleaned) = mpsc::channel();
            let app = App::builder()
                .get(
                    "/output",
                    move |ctx: &RequestContext, request: &mut Request| {
                        let cleanup_events = Arc::clone(&handler_events);
                        let cleaned_tx = cleaned_tx.clone();
                        ctx.cleanup_stack().push(Box::new(move || {
                            Box::pin(async move {
                                let mut events = cleanup_events.lock().unwrap();
                                assert!(events.contains(&"producer dropped"));
                                assert!(!events.contains(&"cleanup"));
                                events.push("cleanup");
                                cleaned_tx.send(()).unwrap();
                            })
                        }));
                        let background_events = Arc::clone(&handler_events);
                        let background = fastapi_core::BackgroundTasks::new();
                        background.add(move || {
                            background_events.lock().unwrap().push("background");
                        });
                        request.insert_extension(background);
                        let gate = Arc::clone(&handler_gate);
                        let ready = quiet.then(|| {
                            Box::pin(async move { gate.subscribe().wait().await })
                                as Pin<Box<dyn Future<Output = ()> + Send>>
                        });
                        std::future::ready(Response::ok().body(ResponseBody::stream(Producer {
                            ready,
                            sent: false,
                            quiet,
                            events: Arc::clone(&handler_events),
                        })))
                    },
                )
                .build();
            let config = ServerConfig::new("127.0.0.1:0")
                .with_request_timeout_secs(5)
                .with_response_write_timeout(timeout)
                .with_drain_timeout(Duration::from_millis(200));
            let (server, addr, thread) = spawn_configured_cleanup_server(app, handler_mode, config);
            Self {
                server,
                addr,
                thread: Some(thread),
                gate,
                events,
                cleaned,
            }
        }

        fn begin(&self) -> TcpStream {
            let mut client = TcpStream::connect(self.addr).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client
                .write_all(b"GET /output HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                client.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            assert!(head.starts_with(b"HTTP/1.1 200"));
            client
        }

        fn await_cleanup(&self, success: bool) {
            self.cleaned
                .recv_timeout(Duration::from_secs(3))
                .expect("bounded response cleanup");
            let events = self.events.lock().unwrap();
            assert_eq!(
                events.iter().filter(|event| **event == "cleanup").count(),
                1
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| **event == "producer dropped")
                    .count(),
                1
            );
            assert_eq!(events.contains(&"background"), success);
            let position = |event| events.iter().position(|seen| *seen == event).unwrap();
            assert!(position("producer dropped") < position("cleanup"));
            if success {
                assert!(position("producer dropped") < position("background"));
                assert!(position("background") < position("cleanup"));
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.shutdown();
            self.gate.shutdown();
            drop(TcpStream::connect(self.addr));
            if let Some(thread) = self.thread.take() {
                let result = thread.join();
                if !std::thread::panicking() {
                    result.expect("output timeout server join");
                }
            }
        }
    }

    #[test]
    fn stopped_reader_expires_output_before_producer_cleanup() {
        for handler_mode in [false, true] {
            let fixture = Fixture::spawn(handler_mode, false, Duration::from_millis(250));
            let mut client = fixture.begin();
            fixture.await_cleanup(false);
            let mut tail = Vec::new();
            match client.read_to_end(&mut tail) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                Err(error) => panic!("timed-out connection must close: {error}"),
            }
            assert!(
                tail.len() < RESPONSE_BYTES,
                "timeout must abandon the unsent body"
            );
            assert!(
                !tail.ends_with(b"0\r\n\r\n"),
                "no successful chunked terminator"
            );
        }
    }

    #[test]
    fn quiet_producer_is_not_an_output_stall() {
        for handler_mode in [false, true] {
            let fixture = Fixture::spawn(handler_mode, true, Duration::from_millis(100));
            let mut client = fixture.begin();
            std::thread::sleep(Duration::from_millis(300));
            assert!(matches!(
                fixture.cleaned.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            fixture.gate.shutdown();
            let mut tail = Vec::new();
            client.read_to_end(&mut tail).unwrap();
            assert!(
                tail.windows(b"resumed".len())
                    .any(|bytes| bytes == b"resumed")
            );
            assert!(tail.ends_with(b"0\r\n\r\n"));
            fixture.await_cleanup(true);
        }
    }

    #[test]
    fn zero_disables_output_timeout_and_reading_resumes_delivery() {
        for handler_mode in [false, true] {
            let fixture = Fixture::spawn(handler_mode, false, Duration::ZERO);
            let mut client = fixture.begin();
            std::thread::sleep(Duration::from_millis(400));
            assert!(matches!(
                fixture.cleaned.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            let mut tail = Vec::new();
            client.read_to_end(&mut tail).unwrap();
            assert!(tail.len() > RESPONSE_BYTES);
            assert!(tail.ends_with(b"0\r\n\r\n"));
            fixture.await_cleanup(true);
        }
    }
}

#[test]
fn middleware_routing_headers_and_preflight_reach_tcp_app_and_handler_consumers() {
    for handler_mode in [false, true] {
        let calls = Arc::new(AtomicU64::new(0));
        let handler_calls = Arc::clone(&calls);
        let app = App::builder()
            .get("/known", move |_, _| {
                handler_calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(
                    Response::ok().body(ResponseBody::Bytes(b"known route".to_vec())),
                )
            })
            .middleware(fastapi_core::RequestIdMiddleware::new())
            .middleware(fastapi_core::SecurityHeaders::new())
            .middleware(fastapi_core::Cors::new().allow_origin("https://client.example"))
            .build();
        let (server, addr, server_thread) = spawn_cleanup_server(app, handler_mode);
        for (method, path, status, allow, preflight) in [
            ("GET", "/known", 200, None, false),
            ("GET", "/missing", 404, None, false),
            ("DELETE", "/known", 405, Some("GET, HEAD"), false),
            ("OPTIONS", "/known", 204, Some("GET, HEAD, OPTIONS"), false),
            ("OPTIONS", "/known", 204, None, true),
            ("OPTIONS", "/known", 403, None, true),
        ] {
            let origin = if status == 403 {
                "https://other.example"
            } else {
                "https://client.example"
            };
            let preflight_header = if preflight {
                "Access-Control-Request-Method: GET\r\n"
            } else {
                ""
            };
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nOrigin: {origin}\r\n{preflight_header}\r\n"
            );
            let bytes = exchange_response(addr, &request);
            let response = std::str::from_utf8(&bytes).expect("UTF-8 response");
            let (head, body) = response
                .split_once("\r\n\r\n")
                .expect("complete HTTP headers");
            assert!(
                head.starts_with(&format!("HTTP/1.1 {status} ")),
                "{response}"
            );
            let headers: Vec<_> = head
                .lines()
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .collect();
            let header = |name: &str| {
                headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value.trim())
            };
            assert_eq!(header("allow"), allow);
            assert_eq!(header("x-content-type-options"), Some("nosniff"));
            assert!(header("x-request-id").is_some_and(|value| !value.is_empty()));
            assert_eq!(
                header("access-control-allow-origin"),
                (status != 403).then_some(origin)
            );
            if preflight && status == 204 {
                assert!(
                    header("access-control-allow-methods")
                        .expect("preflight methods")
                        .split(", ")
                        .any(|method| method == "GET")
                );
            }
            if status == 200 {
                assert_eq!(body, "known route");
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.shutdown();
        drop(TcpStream::connect(addr));
        server_thread.join().expect("middleware server join");
    }
}

#[test]
fn handler_deadline_releases_registered_dependency() {
    let released = Arc::new(AtomicBool::new(false));
    let cleanup_released = Arc::clone(&released);
    let app = App::builder()
        .get(
            "/stuck-resource",
            move |ctx: &RequestContext, _req: &mut Request| {
                let cleanup_released = Arc::clone(&cleanup_released);
                ctx.cleanup_stack().push(Box::new(move || {
                    Box::pin(async move {
                        cleanup_released.store(true, Ordering::SeqCst);
                    })
                }));
                std::future::pending::<Response>()
            },
        )
        .build();
    let config = ServerConfig::new("127.0.0.1:0").with_request_timeout(Time::from_millis(300));
    let (server, addr, server_thread) = spawn_app_server(app, config);
    let response = get_response(addr, "/stuck-resource");
    assert!(response.starts_with(b"HTTP/1.1 504"));
    assert!(
        String::from_utf8_lossy(&response)
            .to_ascii_lowercase()
            .contains("connection: close")
    );
    assert!(
        released.load(Ordering::SeqCst),
        "deadline must finalize the retained request context"
    );
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("deadline server join");
}

#[test]
fn http1_stream_and_background_use_resource_before_cleanup() {
    for handler_mode in [false, true] {
        let events = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let handler_events = Arc::clone(&events);
        let app = App::builder()
            .state(Arc::clone(&handler_events))
            .route_entry(fastapi_core::app::RouteEntry::new_boxed(
                fastapi_core::Method::Get,
                "/resource",
                |ctx: &RequestContext, req: &mut Request| {
                    Box::pin(async move {
                        let fastapi_core::State(handler_events) = fastapi_core::State::<
                            Arc<std::sync::Mutex<Vec<&'static str>>>,
                        >::from_request(
                            ctx, req
                        )
                        .await
                        .expect("configured state on TCP request");
                        let released = Arc::new(AtomicBool::new(false));
                        let cleanup_released = Arc::clone(&released);
                        let cleanup_events = Arc::clone(&handler_events);
                        ctx.cleanup_stack().push(Box::new(move || {
                            Box::pin(async move {
                                cleanup_released.store(true, Ordering::SeqCst);
                                cleanup_events.lock().expect("events").push("cleanup");
                            })
                        }));
                        let background_released = Arc::clone(&released);
                        let background_events = Arc::clone(&handler_events);
                        let tasks = fastapi_core::BackgroundTasks::new();
                        tasks.add(move || {
                            assert!(!background_released.load(Ordering::SeqCst));
                            background_events.lock().expect("events").push("background");
                        });
                        req.insert_extension(tasks);
                        let body_events = Arc::clone(&handler_events);
                        let body = asupersync::stream::iter(std::iter::once_with(move || {
                            assert!(!released.load(Ordering::SeqCst));
                            body_events.lock().expect("events").push("body");
                            b"resource live".to_vec()
                        }));
                        Response::ok().body(ResponseBody::stream(body))
                    })
                },
            ))
            .build();
        let (server, addr, server_thread) = spawn_cleanup_server(app, handler_mode);
        let response = get_response(addr, "/resource");
        assert!(response.starts_with(b"HTTP/1.1 200"));
        assert!(String::from_utf8_lossy(&response).contains("resource live"));
        assert!(
            response.ends_with(b"0\r\n\r\n"),
            "chunked response must finish"
        );
        assert_eq!(
            *events.lock().expect("events"),
            ["body", "background", "cleanup"]
        );
        server.shutdown();
        drop(TcpStream::connect(addr));
        server_thread.join().expect("streaming server join");
    }
}

fn spawn_cleanup_server(
    app: App,
    handler_mode: bool,
) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    spawn_configured_cleanup_server(app, handler_mode, ServerConfig::new("127.0.0.1:0"))
}

fn spawn_configured_cleanup_server(
    app: App,
    handler_mode: bool,
    config: ServerConfig,
) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    if !handler_mode {
        return spawn_app_server(app, config);
    }
    let server = Arc::new(TcpServer::new(config));
    let (addr_tx, addr_rx) = mpsc::channel();
    let thread_server = Arc::clone(&server);
    let server_thread = std::thread::spawn(move || {
        let reactor = create_reactor().expect("reactor");
        let rt = RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        rt.block_on(async move {
            let cx = Cx::current().expect("runtime Cx");
            let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            addr_tx
                .send(listener.local_addr().expect("address"))
                .expect("send address");
            let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
            let result = thread_server.serve_on_handler(&cx, listener, handler).await;
            assert!(
                matches!(result, Err(fastapi_http::ServerError::Shutdown)),
                "explicit server drain must return Shutdown: {result:?}"
            );
        });
    });
    (
        server,
        addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server address"),
        server_thread,
    )
}

/// An HTTP/1.0 client can pipeline behind a known-length stream. A stream
/// with no declared length consumes the connection through EOF, even when
/// the client has already sent another request and requested persistence.
#[test]
fn http10_streams_respect_wire_boundaries_before_the_next_request() {
    for handler_mode in [false, true] {
        let health_calls = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&health_calls);
        let app = App::builder()
            .get("/stream", |_, request| {
                let known = request.query() == Some("known");
                // Handler-side request edits must not change the peer's wire protocol.
                request.set_version(fastapi_core::HttpVersion::Http11);
                let mut response = Response::ok()
                    .header("connection", b"keep-alive".to_vec())
                    .header("trailer", b"X-Checksum".to_vec())
                    .body(ResponseBody::stream(asupersync::stream::iter([
                        b"prefix".to_vec(),
                        b"tail".to_vec(),
                    ])));
                if known {
                    response = response.header("content-length", b"10".to_vec());
                }
                std::future::ready(response)
            })
            .get("/health", move |_, _| {
                observed.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Response::ok().body_text("healthy"))
            })
            .build();
        let (server, addr, thread) = spawn_cleanup_server(app, handler_mode);
        for known in [false, true] {
            let mut client = TcpStream::connect(addr).expect("connect");
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let query = if known { "?known" } else { "" };
            write!(
                client,
                "GET /stream{query} HTTP/1.0\r\nConnection: keep-alive\r\n\r\nGET /health HTTP/1.0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
            let mut bytes = String::new();
            client.read_to_string(&mut bytes).unwrap();
            let (head, rest) = bytes.split_once("\r\n\r\n").expect("response head");
            let head = head.to_ascii_lowercase();
            assert!(!head.contains("transfer-encoding") && !head.contains("trailer"));
            if known {
                assert!(head.lines().any(|line| line == "content-length: 10"));
                assert!(head.lines().any(|line| line == "connection: keep-alive"));
                assert!(rest.starts_with("prefixtailHTTP/1.1 200 "));
                assert!(rest.ends_with("\r\n\r\nhealthy"));
            } else {
                assert!(!head.contains("content-length"));
                assert!(head.lines().any(|line| line == "connection: close"));
                assert_eq!(rest, "prefixtail");
            }
            assert_eq!(health_calls.load(Ordering::SeqCst), u64::from(known));
        }
        server.shutdown();
        thread.join().expect("server join");
    }
}

#[test]
fn response_write_error_still_cleans_up_and_skips_background_tasks() {
    let released = Arc::new(AtomicBool::new(false));
    let background_ran = Arc::new(AtomicBool::new(false));
    let (addr_tx, addr_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();
    let cleanup_released = Arc::clone(&released);
    let task_ran = Arc::clone(&background_ran);
    let server_thread = std::thread::spawn(move || {
        let reactor = create_reactor().expect("reactor");
        let rt = RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        rt.block_on(async move {
            let cx = Cx::current().expect("runtime Cx");
            let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            addr_tx
                .send(listener.local_addr().expect("address"))
                .expect("send address");
            let (mut stream, peer) = listener.accept().await.expect("accept");
            // A real socket with its write half closed deterministically fails the response write.
            stream
                .shutdown(std::net::Shutdown::Write)
                .expect("close write half");
            let expected_error = fastapi_http::write_all(&mut stream, b"closed-write probe")
                .await
                .expect_err("real socket write must fail")
                .kind();
            let config = ServerConfig::new("127.0.0.1:0");
            let result = fastapi_http::process_connection(
                &cx,
                &AtomicU64::new(0),
                stream,
                peer,
                &config,
                move |ctx, req| {
                    let cleanup_released = Arc::clone(&cleanup_released);
                    ctx.cleanup_stack().push(Box::new(move || {
                        Box::pin(async move {
                            cleanup_released.store(true, Ordering::SeqCst);
                        })
                    }));
                    let task_ran = Arc::clone(&task_ran);
                    let tasks = fastapi_core::BackgroundTasks::new();
                    tasks.add(move || task_ran.store(true, Ordering::SeqCst));
                    req.insert_extension(tasks);
                    std::future::ready(
                        Response::ok().body(ResponseBody::Bytes(b"write must fail".to_vec())),
                    )
                },
            )
            .await;
            result_tx
                .send((result, expected_error))
                .expect("send write result");
        });
    });
    let addr = addr_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server address");
    let mut client = TcpStream::connect(addr).expect("connect");
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("request");
    let (result, expected_error) = result_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("write result");
    match result {
        Err(fastapi_http::ServerError::Io(err)) => {
            assert_eq!(err.kind(), expected_error);
        }
        result => panic!("original socket write error must survive teardown: {result:?}"),
    }
    assert!(released.load(Ordering::SeqCst));
    assert!(!background_ran.load(Ordering::SeqCst));
    server_thread.join().expect("write-error server join");
}

fn spawn_app_server(
    app: App,
    config: ServerConfig,
) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    let server = Arc::new(TcpServer::new(config));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let reactor = create_reactor().expect("test reactor must build");
            let rt = RuntimeBuilder::current_thread()
                .with_reactor(reactor)
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = Cx::current().expect("test runtime must install an ambient Cx");
                let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind must succeed");
                let local_addr = listener.local_addr().expect("local_addr must work");
                addr_tx.send(local_addr).expect("addr send must succeed");
                let _ = server.serve_on_app(&cx, listener, app).await;
            });
        })
    };

    let addr = addr_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server must report addr");
    (server, addr, server_thread)
}

fn get_response(addr: SocketAddr, path: &str) -> Vec<u8> {
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    exchange_response(addr, &request)
}

fn exchange_response(addr: SocketAddr, request: &str) -> Vec<u8> {
    let mut stream = TcpStream::connect(addr).expect("connect must succeed");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set_read_timeout must succeed");
    stream
        .write_all(request.as_bytes())
        .expect("request write must succeed");

    let mut response = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => response.extend_from_slice(&buf[..n]),
            Err(err) => panic!("response read must not time out or fail: {err}"),
        }
    }
    response
}

/// A handler that never completes must be abandoned at the request deadline
/// and answered with 504 — under the pre-fix behavior (post-hoc elapsed
/// check after awaiting the handler to completion) this request would hang
/// until the client read timeout instead.
#[test]
fn stuck_handler_gets_504_at_deadline_and_connection_closes() {
    let app = App::builder()
        .get("/stuck", |_ctx: &RequestContext, _req: &mut Request| {
            std::future::pending::<Response>()
        })
        .build();
    let config = ServerConfig::new("127.0.0.1:0").with_request_timeout(Time::from_millis(300));
    let (_server, addr, _server_thread) = spawn_app_server(app, config);

    let started = Instant::now();
    let response = get_response(addr, "/stuck");
    let elapsed = started.elapsed();

    let head = String::from_utf8_lossy(&response);
    assert!(
        head.starts_with("HTTP/1.1 504"),
        "stuck handler must be answered with 504 at the deadline, got: {head}"
    );
    assert!(
        head.to_ascii_lowercase().contains("connection: close"),
        "an abandoned request must close its connection, got: {head}"
    );
    assert!(
        elapsed >= Duration::from_millis(200),
        "504 must come from the deadline race, not an instant failure ({elapsed:?})"
    );
}

/// An in-budget handler is delivered unchanged, and it observes the request
/// deadline via `RequestContext` (set, on the runtime clock, not yet
/// exceeded).
#[test]
fn fast_handler_unaffected_and_observes_deadline() {
    let app = App::builder()
        .get("/fast", |ctx: &RequestContext, _req: &mut Request| {
            let deadline_visible = ctx.deadline().is_some() && !ctx.deadline_exceeded();
            async move {
                let body = if deadline_visible {
                    "deadline-ok"
                } else {
                    "deadline-missing"
                };
                Response::with_status(StatusCode::OK)
                    .body(ResponseBody::Bytes(body.as_bytes().to_vec()))
            }
        })
        .build();
    let config = ServerConfig::new("127.0.0.1:0").with_request_timeout(Time::from_secs(30));
    let (_server, addr, _server_thread) = spawn_app_server(app, config);

    let response = get_response(addr, "/fast");
    let head = String::from_utf8_lossy(&response);
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "in-budget handler must be delivered unchanged, got: {head}"
    );
    assert!(
        head.contains("deadline-ok"),
        "handler must observe an unexceeded request deadline on RequestContext, got: {head}"
    );
}
