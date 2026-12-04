//! Live SSE timing, framing, and failure cleanup through both HTTP/1 owners.

use asupersync::Cx;
use asupersync::runtime::{RuntimeBuilder, reactor::create_reactor};
use asupersync::stream::Stream;
use fastapi_core::{App, Request, RequestContext, SseConfig, SseEvent, SseResponse};
use fastapi_http::{ServerConfig, TcpServer};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::pin::Pin;
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);
type Events = Arc<Mutex<Vec<&'static str>>>;

enum Step {
    Event(Result<SseEvent, io::Error>),
    End,
}

#[derive(Default)]
struct Pending {
    queue: VecDeque<Step>,
    waker: Option<Waker>,
}

#[derive(Clone, Default)]
struct SourceControl(Arc<Mutex<Pending>>);

impl SourceControl {
    fn push(&self, step: Step) {
        let waker = {
            let mut pending = self.0.lock().unwrap();
            pending.queue.push_back(step);
            pending.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

struct Source {
    control: SourceControl,
    events: Events,
}

impl Stream for Source {
    type Item = Result<SseEvent, io::Error>;

    fn poll_next(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut pending = self.control.0.lock().unwrap();
        match pending.queue.pop_front() {
            Some(Step::Event(event)) => Poll::Ready(Some(event)),
            Some(Step::End) => Poll::Ready(None),
            None => {
                pending.waker = Some(task.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.control.0.lock().unwrap().waker = None;
        self.events.lock().unwrap().push("producer dropped");
    }
}

struct Fixture {
    server: Arc<TcpServer>,
    address: SocketAddr,
    thread: Option<std::thread::JoinHandle<()>>,
    control: SourceControl,
    events: Events,
    cleaned: mpsc::Receiver<()>,
}

impl Fixture {
    fn spawn(handler_mode: bool) -> Self {
        let control = SourceControl::default();
        control.push(Step::Event(Ok(SseEvent::new("first").id("1"))));
        let events = Events::default();
        let (cleaned_tx, cleaned) = mpsc::channel();
        let route_control = control.clone();
        let route_events = Arc::clone(&events);
        let app = Arc::new(
            App::builder()
                .get(
                    "/events",
                    move |context: &RequestContext, request: &mut Request| {
                        let cleanup_events = Arc::clone(&route_events);
                        let cleaned_tx = cleaned_tx.clone();
                        context.cleanup_stack().push(Box::new(move || {
                            Box::pin(async move {
                                let mut events = cleanup_events.lock().unwrap();
                                assert!(events.contains(&"producer dropped"));
                                events.push("cleanup");
                                cleaned_tx.send(()).unwrap();
                            })
                        }));
                        let background_events = Arc::clone(&route_events);
                        request.background_tasks().add(move || {
                            background_events.lock().unwrap().push("background");
                        });
                        let response = SseResponse::with_config(
                            Source {
                                control: route_control.clone(),
                                events: Arc::clone(&route_events),
                            },
                            SseConfig::new()
                                .keep_alive_secs(1)
                                .keep_alive_comment("heartbeat"),
                        )
                        .with_context(context.cx())
                        .into_response();
                        std::future::ready(response)
                    },
                )
                .build(),
        );
        let server = Arc::new(TcpServer::new(
            ServerConfig::new("127.0.0.1:0")
                .with_request_timeout_secs(10)
                .with_drain_timeout(Duration::from_millis(100)),
        ));
        let thread_server = Arc::clone(&server);
        let (address_tx, address_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = RuntimeBuilder::current_thread()
                .with_reactor(create_reactor().unwrap())
                .build()
                .unwrap();
            runtime.block_on(async move {
                let context = Cx::current().unwrap();
                let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .unwrap();
                address_tx.send(listener.local_addr().unwrap()).unwrap();
                if handler_mode {
                    let _ = thread_server
                        .serve_on_handler(&context, listener, app)
                        .await;
                } else {
                    let _ = thread_server.serve_on_app(&context, listener, app).await;
                }
            });
        });
        Self {
            server,
            address: address_rx.recv_timeout(CLIENT_TIMEOUT).unwrap(),
            thread: Some(thread),
            control,
            events,
            cleaned,
        }
    }

    fn connect(&self) -> TcpStream {
        let mut client = TcpStream::connect(self.address).unwrap();
        client.set_read_timeout(Some(CLIENT_TIMEOUT)).unwrap();
        client.set_write_timeout(Some(CLIENT_TIMEOUT)).unwrap();
        client
            .write_all(b"GET /events HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            client.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
            assert!(head.len() < 16_384);
        }
        let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200"));
        assert!(head.contains("content-type: text/event-stream\r\n"));
        assert!(head.contains("transfer-encoding: chunked\r\n"));
        client
    }

    fn assert_cleanup(&self, success: bool) {
        self.cleaned
            .recv_timeout(CLIENT_TIMEOUT)
            .expect("SSE cleanup");
        assert_eq!(
            *self.events.lock().unwrap(),
            if success {
                vec!["producer dropped", "background", "cleanup"]
            } else {
                vec!["producer dropped", "cleanup"]
            }
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.shutdown();
        self.control.push(Step::End);
        // Wake an accept loop if the runtime was between requests.
        drop(TcpStream::connect(self.address));
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }
}

fn chunk(client: &mut TcpStream) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        let mut byte = [0];
        client.read_exact(&mut byte).unwrap();
        line.push(byte[0]);
        assert!(line.len() < 64);
    }
    let line = std::str::from_utf8(&line).unwrap().trim();
    let length = usize::from_str_radix(line, 16).unwrap();
    assert!(length < 65_536);
    let mut body = vec![0; length];
    client.read_exact(&mut body).unwrap();
    let mut crlf = [0; 2];
    client.read_exact(&mut crlf).unwrap();
    assert_eq!(&crlf, b"\r\n");
    (length != 0).then_some(body)
}

#[test]
fn quiet_sse_delivers_configured_heartbeat_then_finishes_on_producer_eof() {
    for handler_mode in [false, true] {
        let fixture = Fixture::spawn(handler_mode);
        let mut client = fixture.connect();
        assert_eq!(chunk(&mut client).unwrap(), b"id: 1\ndata: first\n\n");
        // The producer remains pending. This must arrive on its one-second timer,
        // before the five-second client timeout, without another source event.
        assert_eq!(chunk(&mut client).unwrap(), b": heartbeat\n\n");
        fixture.control.push(Step::End);
        fixture.assert_cleanup(true);
        // A heartbeat already written before EOF was requested is harmless.
        while let Some(bytes) = chunk(&mut client) {
            assert_eq!(bytes, b": heartbeat\n\n");
        }
    }
}

#[test]
fn failed_sse_does_not_emit_a_successful_chunked_terminator() {
    for handler_mode in [false, true] {
        let fixture = Fixture::spawn(handler_mode);
        let mut client = fixture.connect();
        assert_eq!(chunk(&mut client).unwrap(), b"id: 1\ndata: first\n\n");
        fixture.control.push(Step::Event(Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "subscription failed",
        ))));
        let mut tail = Vec::new();
        if let Err(error) = client.read_to_end(&mut tail) {
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        }
        assert!(
            !tail.ends_with(b"0\r\n\r\n"),
            "failed SSE must not send the final zero chunk"
        );
        fixture.assert_cleanup(false);
    }
}

#[test]
fn disconnecting_sse_releases_its_pending_producer_before_cleanup() {
    for handler_mode in [false, true] {
        let fixture = Fixture::spawn(handler_mode);
        let mut client = fixture.connect();
        assert_eq!(chunk(&mut client).unwrap(), b"id: 1\ndata: first\n\n");
        assert_eq!(chunk(&mut client).unwrap(), b": heartbeat\n\n");
        client.shutdown(std::net::Shutdown::Both).unwrap();
        drop(client);
        fixture.assert_cleanup(false);
    }
}
