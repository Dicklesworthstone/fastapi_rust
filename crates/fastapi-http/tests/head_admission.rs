//! Request heads are admitted before their bodies are read.
//!
//! `ServerConfig::pre_body_validators` runs "after parsing headers but before
//! any body is read", and gates `Expect: 100-continue`. These tests drive the
//! three HTTP/1.1 connection loops (App, Handler and the closure-based
//! `process_connection`), the App loop both from `serve_on_app` and from the
//! per-connection tasks of `serve_on_app_concurrent`, over real TCP with a
//! client that sends only the head and then waits, as an
//! `Expect: 100-continue` client does. The keep-alive timeout is 10 s and
//! every client read gives up after 5 s, so a server that waits for body
//! bytes before deciding cannot pass.
//!
//! Later tests cover `ServerConfig::request_read_timeout` (a request that
//! trickles in, each byte inside the keep-alive timeout, still has to finish
//! arriving by the deadline) and the final status every parser refusal gets.

use asupersync::Cx;
use asupersync::runtime::{RuntimeBuilder, reactor::create_reactor};
use fastapi_core::{App, Request, RequestContext, Response, ResponseBody};
use fastapi_http::{ExpectHandler, FnValidator, ParseLimits, ServerConfig, TcpServer};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The declared body length the test validator admits.
const DECLARED_CAP: usize = 1024;
/// How long a test client waits for any one read.
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
enum Mode {
    App,
    /// The App loop, one spawned task per connection.
    AppConcurrent,
    Handler,
    Closure,
}

const MODES: [Mode; 4] = [Mode::App, Mode::AppConcurrent, Mode::Handler, Mode::Closure];

struct Running {
    server: Arc<TcpServer>,
    addr: SocketAddr,
    thread: JoinHandle<()>,
    calls: Arc<AtomicUsize>,
}

impl Running {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn stop(self) {
        self.server.shutdown();
        drop(TcpStream::connect(self.addr));
        self.thread.join().expect("server thread join");
    }
}

fn declared_cap(request: &Request) -> Result<(), Response> {
    let declared = request
        .headers()
        .get("content-length")
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.trim().parse::<usize>().ok());
    match declared {
        Some(length) if length > DECLARED_CAP => Err(ExpectHandler::payload_too_large(format!(
            "declared {length} bytes; max {DECLARED_CAP}"
        ))),
        _ => Ok(()),
    }
}

fn config() -> ServerConfig {
    ServerConfig::new("127.0.0.1:0")
        .with_keep_alive_timeout(Duration::from_secs(10))
        .with_allowed_hosts(["localhost"])
        .with_pre_body_validator(FnValidator::new("declared-cap", declared_cap))
}

fn ok_response() -> Response {
    Response::ok().body(ResponseBody::Bytes(b"handled".to_vec()))
}

fn spawn(mode: Mode, config: ServerConfig) -> Running {
    spawn_with_body_limit(mode, config, 4096)
}

fn spawn_with_body_limit(mode: Mode, config: ServerConfig, body_limit: usize) -> Running {
    let calls = Arc::new(AtomicUsize::new(0));
    let server = Arc::new(TcpServer::new(config));
    let (addr_tx, addr_rx) = mpsc::channel();
    let thread_server = Arc::clone(&server);
    let thread_calls = Arc::clone(&calls);
    let thread = std::thread::spawn(move || {
        let reactor = create_reactor().expect("reactor");
        let runtime = RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            let cx = Cx::current().expect("runtime Cx");
            let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            addr_tx
                .send(listener.local_addr().expect("address"))
                .expect("send address");
            let app_calls = Arc::clone(&thread_calls);
            let app = App::builder()
                .config(fastapi_core::AppConfig::new().max_body_size(body_limit))
                .get("/body-limit", |ctx: &RequestContext, _: &mut Request| {
                    std::future::ready(Response::ok().body(ResponseBody::Bytes(
                        ctx.max_body_size().to_string().into_bytes(),
                    )))
                })
                .post("/upload", move |_: &RequestContext, _: &mut Request| {
                    app_calls.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(ok_response())
                })
                .build();
            let _ = match mode {
                Mode::App => {
                    thread_server
                        .serve_on_app(&cx, listener, Arc::new(app))
                        .await
                }
                Mode::AppConcurrent => {
                    thread_server
                        .serve_on_app_concurrent(&cx, listener, Arc::new(app))
                        .await
                }
                Mode::Handler => {
                    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
                    thread_server.serve_on_handler(&cx, listener, handler).await
                }
                Mode::Closure => {
                    thread_server
                        .serve_on(&cx, listener, move |_ctx, _req| {
                            thread_calls.fetch_add(1, Ordering::SeqCst);
                            std::future::ready(ok_response())
                        })
                        .await
                }
            };
        });
    });
    let addr = addr_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server address");
    Running {
        server,
        addr,
        thread,
        calls,
    }
}

fn connect(addr: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(CLIENT_READ_TIMEOUT))
        .expect("read timeout");
    stream
}

#[test]
fn app_body_limit_reaches_handlers_served_over_tcp() {
    for mode in [Mode::App, Mode::Handler] {
        let running = spawn(mode, config());
        let mut stream = connect(running.addr);
        stream
            .write_all(b"GET /body-limit HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let response = read_to_end(&mut stream);
        running.stop();
        assert!(
            response.starts_with("HTTP/1.1 200 "),
            "{mode:?}: {response:?}"
        );
        assert!(response.ends_with("4096"), "{mode:?}: {response:?}");
    }
}

#[test]
fn app_body_limit_rejects_declared_lengths_before_continue() {
    for mode in [Mode::App, Mode::AppConcurrent, Mode::Handler] {
        let running = spawn_with_body_limit(mode, ServerConfig::new("127.0.0.1:0"), 4);
        for expect in ["", "Expect: 100-continue\r\n"] {
            let mut stream = connect(running.addr);
            stream
                .write_all(
                    format!(
                        "POST /upload HTTP/1.1\r\nHost: localhost\r\n\
                         Content-Length: 5\r\n{expect}\r\n"
                    )
                    .as_bytes(),
                )
                .expect("head");
            let started = Instant::now();
            let response = read_to_end(&mut stream);
            assert!(
                response.starts_with("HTTP/1.1 413 "),
                "{mode:?}: {response:?}"
            );
            assert!(!response.contains("100 Continue"), "{mode:?}: {response:?}");
            assert!(started.elapsed() < CLIENT_READ_TIMEOUT, "{mode:?}");
            assert!(response.to_ascii_lowercase().contains("connection: close"));
        }
        assert_eq!(running.calls(), 0, "{mode:?}");
        running.stop();
    }
}

#[test]
fn app_body_limit_rejects_chunked_overflow_before_chunk_data() {
    for mode in [Mode::App, Mode::AppConcurrent, Mode::Handler] {
        let running = spawn_with_body_limit(mode, ServerConfig::new("127.0.0.1:0"), 4);
        // Refuse both an oversized first chunk and a later chunk whose declared
        // length takes the decoded total past the cap. Neither sends its data.
        for chunks in ["5\r\n", "2\r\nab\r\n3\r\n"] {
            let mut stream = connect(running.addr);
            stream
                .write_all(
                    format!(
                        "POST /upload HTTP/1.1\r\nHost: localhost\r\n\
                         Transfer-Encoding: chunked\r\n\r\n{chunks}"
                    )
                    .as_bytes(),
                )
                .expect("chunk header");
            let started = Instant::now();
            let response = read_to_end(&mut stream);
            assert!(
                response.starts_with("HTTP/1.1 413 "),
                "{mode:?}: {response:?}"
            );
            assert!(started.elapsed() < CLIENT_READ_TIMEOUT, "{mode:?}");
        }
        assert_eq!(running.calls(), 0, "{mode:?}");
        running.stop();
    }
}

#[test]
fn app_body_limit_accepts_exact_and_zero_limits_with_both_framings() {
    for mode in [Mode::App, Mode::AppConcurrent, Mode::Handler] {
        for limit in [0, 4] {
            let running = spawn_with_body_limit(mode, ServerConfig::new("127.0.0.1:0"), limit);
            let body = "x".repeat(limit);
            let chunked = if limit == 0 {
                "0\r\n\r\n".to_owned()
            } else {
                "2\r\nxx\r\n2\r\nxx\r\n0\r\n\r\n".to_owned()
            };
            for (framing, payload) in [
                (format!("Content-Length: {limit}"), body),
                ("Transfer-Encoding: chunked".to_owned(), chunked),
            ] {
                let mut stream = connect(running.addr);
                stream
                    .write_all(
                        format!(
                            "POST /upload HTTP/1.1\r\nHost: localhost\r\n\
                             Connection: close\r\n{framing}\r\n\r\n{payload}"
                        )
                        .as_bytes(),
                    )
                    .expect("request");
                let response = read_to_end(&mut stream);
                assert!(
                    response.starts_with("HTTP/1.1 200 "),
                    "{mode:?}: {response:?}"
                );
            }
            assert_eq!(running.calls(), 2, "{mode:?}, limit={limit}");
            running.stop();
        }
    }
}

#[test]
fn app_body_limit_can_raise_the_default_parser_body_cap() {
    let body_size = 1024 * 1024 + 1;
    for mode in [Mode::App, Mode::AppConcurrent, Mode::Handler] {
        let limits = ParseLimits {
            max_request_size: body_size + 1024,
            ..ParseLimits::default()
        };
        let config = ServerConfig::new("127.0.0.1:0").with_parse_limits(limits);
        let running = spawn_with_body_limit(mode, config, body_size);
        let mut stream = connect(running.addr);
        stream
            .set_write_timeout(Some(CLIENT_READ_TIMEOUT))
            .expect("write timeout");
        stream
            .write_all(
                format!(
                    "POST /upload HTTP/1.1\r\nHost: localhost\r\n\
                     Content-Length: {body_size}\r\nExpect: 100-continue\r\n\
                     Connection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .expect("head");
        let interim = read_until(&mut stream, head_complete);
        assert_eq!(interim, b"HTTP/1.1 100 Continue\r\n\r\n", "{mode:?}");
        stream.write_all(&vec![b'x'; body_size]).expect("body");
        let response = read_to_end(&mut stream);
        assert!(
            response.starts_with("HTTP/1.1 200 "),
            "{mode:?}: {response:?}"
        );
        assert_eq!(running.calls(), 1, "{mode:?}");
        running.stop();
    }
}

/// Reads until `done` holds for what arrived, EOF, or a read error (such as
/// the client timeout), and returns everything read.
fn read_until(stream: &mut TcpStream, done: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut received = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !done(&received) {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => received.extend_from_slice(&buffer[..read]),
        }
    }
    received
}

fn read_to_end(stream: &mut TcpStream) -> String {
    String::from_utf8_lossy(&read_until(stream, |_| false)).into_owned()
}

fn head_complete(received: &[u8]) -> bool {
    received.windows(4).any(|window| window == b"\r\n\r\n")
}

/// A head declaring more than the validator admits is refused at once,
/// whether or not it asks for `100 Continue`, and never reaches a handler.
#[test]
fn declared_overflow_is_refused_before_its_body_is_sent() {
    for mode in MODES {
        let running = spawn(mode, config());
        for expect in ["", "Expect: 100-continue\r\n"] {
            let mut stream = connect(running.addr);
            let started = Instant::now();
            stream
                .write_all(
                    format!(
                        "POST /upload HTTP/1.1\r\nHost: localhost\r\n\
                         Content-Length: 1000000\r\n{expect}\r\n"
                    )
                    .as_bytes(),
                )
                .expect("head");
            let response = read_to_end(&mut stream);
            assert!(
                response.starts_with("HTTP/1.1 413 "),
                "{mode:?} {expect:?}: a declared overflow needs a 413 before its body: {response:?}"
            );
            assert!(
                !response.contains("100 Continue"),
                "{mode:?} {expect:?}: no 100 for a refused head: {response:?}"
            );
            assert!(
                response.to_ascii_lowercase().contains("connection: close"),
                "{mode:?} {expect:?}: {response:?}"
            );
            assert!(
                started.elapsed() < CLIENT_READ_TIMEOUT,
                "{mode:?} {expect:?}: the refusal must not wait for the body"
            );
        }
        assert_eq!(
            running.calls(),
            0,
            "{mode:?}: no handler for a refused head"
        );
        running.stop();
    }
}

/// A client that waits for `100 Continue` gets it before sending its body,
/// then a single final response from the handler.
#[test]
fn expect_continue_is_answered_before_the_body() {
    for mode in MODES {
        let running = spawn(mode, config());
        let mut stream = connect(running.addr);
        stream
            .write_all(
                b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\
                  Expect: 100-continue\r\nConnection: close\r\n\r\n",
            )
            .expect("head");
        let interim = read_until(&mut stream, head_complete);
        assert_eq!(
            interim, b"HTTP/1.1 100 Continue\r\n\r\n",
            "{mode:?}: 100 Continue must precede the body"
        );
        assert_eq!(running.calls(), 0, "{mode:?}: no handler before the body");
        stream.write_all(b"hello").expect("body");
        let response = read_to_end(&mut stream);
        assert!(
            response.starts_with("HTTP/1.1 200 "),
            "{mode:?}: {response:?}"
        );
        assert_eq!(
            response.matches("100 Continue").count(),
            0,
            "{mode:?}: the 100 is sent once: {response:?}"
        );
        assert!(response.ends_with("handled"), "{mode:?}: {response:?}");
        assert_eq!(running.calls(), 1, "{mode:?}");
        running.stop();
    }
}

/// An HTTP/1.0 client does not wait for `100 Continue`, so its
/// `Expect: 100-continue` is ignored (RFC 9110 section 10.1.1): nothing is
/// sent before the body, then the handler's response.
#[test]
fn an_http10_expectation_is_ignored() {
    for mode in MODES {
        let running = spawn(mode, config());
        let mut stream = connect(running.addr);
        stream
            .write_all(
                b"POST /upload HTTP/1.0\r\nHost: localhost\r\nContent-Length: 5\r\n\
                  Expect: 100-continue\r\n\r\n",
            )
            .expect("head");
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("short read timeout");
        let interim = read_until(&mut stream, |received| !received.is_empty());
        assert!(
            interim.is_empty(),
            "{mode:?}: nothing before an HTTP/1.0 body: {:?}",
            String::from_utf8_lossy(&interim)
        );
        stream
            .set_read_timeout(Some(CLIENT_READ_TIMEOUT))
            .expect("read timeout");
        stream.write_all(b"hello").expect("body");
        let response = String::from_utf8_lossy(&read_until(&mut stream, |received| {
            received.ends_with(b"handled")
        }))
        .into_owned();
        assert!(
            response.starts_with("HTTP/1.1 200 "),
            "{mode:?}: {response:?}"
        );
        assert!(!response.contains("100 Continue"), "{mode:?}: {response:?}");
        assert_eq!(running.calls(), 1, "{mode:?}");
        running.stop();
    }
}

/// An unsupported expectation and a disallowed Host are refused from the
/// head alone, without waiting for the declared body.
#[test]
fn other_head_refusals_do_not_wait_for_the_body() {
    for mode in MODES {
        let running = spawn(mode, config());
        for (head, status) in [
            (
                "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\
                 Expect: 102-processing\r\n\r\n",
                "417 Expectation Failed",
            ),
            (
                "POST /upload HTTP/1.1\r\nHost: elsewhere.example\r\nContent-Length: 5\r\n\r\n",
                "400 Bad Request",
            ),
        ] {
            let mut stream = connect(running.addr);
            stream.write_all(head.as_bytes()).expect("head");
            let response = read_to_end(&mut stream);
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status}\r\n")),
                "{mode:?}: {head:?} needs {status} from its head: {response:?}"
            );
        }
        assert_eq!(running.calls(), 0, "{mode:?}");
        running.stop();
    }
}

/// A body past the parser's request limit gets 413 rather than a bare
/// close, and the server drains the rest so the client can read it.
#[test]
fn a_body_past_the_parser_limit_gets_413() {
    for mode in MODES {
        let limits = ParseLimits {
            max_request_size: 4096,
            ..ParseLimits::default()
        };
        let running = spawn(
            mode,
            ServerConfig::new("127.0.0.1:0")
                .with_keep_alive_timeout(Duration::from_secs(10))
                .with_parse_limits(limits),
        );
        let mut stream = connect(running.addr);
        let mut request =
            b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\n\r\n".to_vec();
        request.resize(request.len() + 65536, b'x');
        stream.write_all(&request).expect("request");
        let response = read_to_end(&mut stream);
        assert!(
            response.starts_with("HTTP/1.1 413 "),
            "{mode:?}: a request past the parser limit needs a 413: {response:?}"
        );
        assert_eq!(running.calls(), 0, "{mode:?}");
        running.stop();
    }
}

/// The request read deadline in the next tests.
const READ_DEADLINE: Duration = Duration::from_secs(1);

fn config_with_read_deadline() -> ServerConfig {
    ServerConfig::new("127.0.0.1:0")
        .with_keep_alive_timeout(Duration::from_secs(3))
        .with_request_read_timeout(READ_DEADLINE)
}

/// A body sent a byte every 200 ms, well inside the 3 s keep-alive timeout,
/// would take 20 s. The request gets 408 at the 1 s read deadline and no
/// handler runs. Without the deadline the server keeps reading and the
/// client's 5 s read timeout ends the test with no response.
#[test]
fn a_trickled_request_gets_408_at_the_read_deadline() {
    for mode in MODES {
        let running = spawn(mode, config_with_read_deadline());
        let mut stream = connect(running.addr);
        stream
            .write_all(b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\n")
            .expect("head");
        let started = Instant::now();
        let mut trickle = stream.try_clone().expect("clone");
        let writer = std::thread::spawn(move || {
            for _ in 0..100 {
                if trickle.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let response = read_to_end(&mut stream);
        let elapsed = started.elapsed();
        drop(stream.shutdown(std::net::Shutdown::Both));
        writer.join().expect("writer join");
        assert!(
            response.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
            "{mode:?}: a trickled request needs a 408: {response:?}"
        );
        assert!(
            response.to_ascii_lowercase().contains("connection: close"),
            "{mode:?}: {response:?}"
        );
        assert!(
            elapsed + Duration::from_millis(50) >= READ_DEADLINE,
            "{mode:?}: the 408 came before the deadline, after {elapsed:?}"
        );
        assert_eq!(
            running.calls(),
            0,
            "{mode:?}: no handler for a refused request"
        );
        running.stop();
    }
}

/// The first bytes of the HTTP/2 preface, a byte every 200 ms with no line
/// end, arrive while the server checks for that preface. They are the start
/// of a request too, so they get 408 at the 1 s deadline. Without it each
/// read waits the 3 s keep-alive timeout, and the connection ends with no
/// response once the bytes stop.
#[test]
fn a_trickled_preface_gets_408_at_the_read_deadline() {
    for mode in MODES {
        let running = spawn(mode, config_with_read_deadline());
        let mut stream = connect(running.addr);
        let started = Instant::now();
        let mut trickle = stream.try_clone().expect("clone");
        let writer = std::thread::spawn(move || {
            for byte in b"PRI * HTTP/2.0" {
                if trickle.write_all(&[*byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let response = read_to_end(&mut stream);
        let elapsed = started.elapsed();
        drop(stream.shutdown(std::net::Shutdown::Both));
        writer.join().expect("writer join");
        assert!(
            response.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
            "{mode:?}: a trickled preface needs a 408: {response:?}"
        );
        assert!(
            elapsed + Duration::from_millis(50) >= READ_DEADLINE,
            "{mode:?}: the 408 came before the deadline, after {elapsed:?}"
        );
        assert_eq!(running.calls(), 0, "{mode:?}");
        running.stop();
    }
}

/// Empty lines before a request line are ignored (RFC 9112 section 2.2),
/// both one sent right after a body and one sent on its own.
#[test]
fn stray_empty_lines_are_ignored() {
    for mode in MODES {
        let running = spawn(mode, config_with_read_deadline());
        let mut stream = connect(running.addr);
        let request = b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello";
        stream.write_all(request).expect("first request");
        stream
            .write_all(b"\r\n")
            .expect("empty line after the body");
        let first = read_until(&mut stream, |received| received.ends_with(b"handled"));
        assert!(
            first.starts_with(b"HTTP/1.1 200 "),
            "{mode:?}: {:?}",
            String::from_utf8_lossy(&first)
        );
        stream.write_all(b"\r\n").expect("empty line alone");
        stream.write_all(request).expect("second request");
        let second = read_until(&mut stream, |received| received.ends_with(b"handled"));
        assert!(
            second.starts_with(b"HTTP/1.1 200 "),
            "{mode:?}: {:?}",
            String::from_utf8_lossy(&second)
        );
        assert_eq!(running.calls(), 2, "{mode:?}");
        running.stop();
    }
}

/// Ignored empty lines still count against the read deadline, so a client
/// sending one every 200 ms, well inside the 3 s keep-alive timeout, gets
/// 408 at the 1 s deadline instead of holding the connection open. If they
/// did not count, the server would keep reading them, and the connection
/// would end with no response once they stopped.
#[test]
fn empty_lines_alone_get_408_at_the_read_deadline() {
    for mode in MODES {
        let running = spawn(mode, config_with_read_deadline());
        let mut stream = connect(running.addr);
        let started = Instant::now();
        let mut trickle = stream.try_clone().expect("clone");
        let writer = std::thread::spawn(move || {
            for _ in 0..20 {
                if trickle.write_all(b"\r\n").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let response = read_to_end(&mut stream);
        let elapsed = started.elapsed();
        drop(stream.shutdown(std::net::Shutdown::Both));
        writer.join().expect("writer join");
        assert!(
            response.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
            "{mode:?}: empty lines alone need a 408: {response:?}"
        );
        assert!(
            elapsed + Duration::from_millis(50) >= READ_DEADLINE,
            "{mode:?}: the 408 came before the deadline, after {elapsed:?}"
        );
        assert_eq!(running.calls(), 0, "{mode:?}");
        running.stop();
    }
}

/// The deadline counts from a request's first byte, not from the last
/// request: a keep-alive connection idle for longer than the deadline still
/// serves its next request.
#[test]
fn idle_time_between_requests_does_not_count_against_the_deadline() {
    for mode in MODES {
        let running = spawn(mode, config_with_read_deadline());
        let mut stream = connect(running.addr);
        let request = b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello";
        stream.write_all(request).expect("first request");
        let first = read_until(&mut stream, |received| received.ends_with(b"handled"));
        assert!(
            first.starts_with(b"HTTP/1.1 200 "),
            "{mode:?}: {:?}",
            String::from_utf8_lossy(&first)
        );
        std::thread::sleep(READ_DEADLINE + Duration::from_millis(500));
        stream.write_all(request).expect("second request");
        let second = read_until(&mut stream, |received| received.ends_with(b"handled"));
        assert!(
            second.starts_with(b"HTTP/1.1 200 "),
            "{mode:?}: an idle connection must still serve: {:?}",
            String::from_utf8_lossy(&second)
        );
        assert_eq!(running.calls(), 2, "{mode:?}");
        running.stop();
    }
}

/// Every request the parser refuses gets its final status and
/// `connection: close`, never a bare close, and no handler runs.
#[test]
fn malformed_requests_get_a_final_status() {
    let limits = ParseLimits {
        max_request_line_len: 256,
        max_header_count: 8,
        max_header_line_len: 256,
        ..ParseLimits::default()
    };
    let long_target = "a".repeat(300);
    let long_value = "v".repeat(300);
    let many_headers = "X-Extra: v\r\n".repeat(10);
    let cases = [
        (
            format!("GET /{long_target} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            "414 URI Too Long",
        ),
        (
            format!("POST /upload HTTP/1.1\r\nHost: localhost\r\n{many_headers}\r\n"),
            "431 Request Header Fields Too Large",
        ),
        (
            format!("POST /upload HTTP/1.1\r\nHost: localhost\r\nX-Long: {long_value}\r\n\r\n"),
            "431 Request Header Fields Too Large",
        ),
        (
            "BREW /upload HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
            "501 Not Implemented",
        ),
        (
            // Not a method at all: a malformed line, not an unknown method.
            "G@T /upload HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
            "400 Bad Request",
        ),
        (
            "POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: gzip\r\n\r\n"
                .to_string(),
            "501 Not Implemented",
        ),
        (
            "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\
             Transfer-Encoding: chunked\r\n\r\nhello"
                .to_string(),
            "400 Bad Request",
        ),
        (
            "POST /upload HTTP/1.1\r\nHost: localhost\r\nBad Header: x\r\n\r\n".to_string(),
            "400 Bad Request",
        ),
        (
            "POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n\
             zz\r\nhello\r\n0\r\n\r\n"
                .to_string(),
            "400 Bad Request",
        ),
    ];
    for mode in MODES {
        let running = spawn(
            mode,
            ServerConfig::new("127.0.0.1:0")
                .with_keep_alive_timeout(Duration::from_secs(10))
                .with_parse_limits(limits.clone()),
        );
        for (request, status) in &cases {
            let mut stream = connect(running.addr);
            stream.write_all(request.as_bytes()).expect("request");
            let response = read_to_end(&mut stream);
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status}\r\n")),
                "{mode:?}: {request:?} needs {status}: {response:?}"
            );
            assert!(
                response.to_ascii_lowercase().contains("connection: close"),
                "{mode:?}: {request:?}: {response:?}"
            );
        }
        assert_eq!(
            running.calls(),
            0,
            "{mode:?}: no handler for a refused request"
        );
        running.stop();
    }
}

/// A request short enough to arrive whole while the server checks for the
/// HTTP/2 preface (24 bytes) is answered, not dropped. This one has no Host,
/// so the answer is 400.
#[test]
fn a_request_read_while_sniffing_is_answered() {
    for mode in MODES {
        let running = spawn(mode, config());
        let mut stream = connect(running.addr);
        stream
            .write_all(b"GET / HTTP/1.0\r\n\r\n")
            .expect("request");
        let response = read_to_end(&mut stream);
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "{mode:?}: a request with no Host needs 400, not silence: {response:?}"
        );
        assert!(
            response.contains("Host header required"),
            "{mode:?}: {response:?}"
        );
        running.stop();
    }
}

/// The HTTP/2 prior-knowledge preface (h2c), then an empty SETTINGS frame.
const H2C_PREFACE_AND_SETTINGS: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0";

/// h2c is served by default: the server answers the client's SETTINGS with
/// its own. Turned off, the preface is parsed as an HTTP/1.1 request whose
/// method, PRI, is not implemented, so it gets 501 and a close, and the
/// HTTP/2 path (no read timeouts, validation only after the body) is never
/// reached.
#[test]
fn h2c_prior_knowledge_can_be_turned_off() {
    for mode in MODES {
        let running = spawn(mode, config());
        let mut stream = connect(running.addr);
        stream.write_all(H2C_PREFACE_AND_SETTINGS).expect("preface");
        let settings = read_until(&mut stream, |received| received.len() >= 9);
        // The client closes first: the HTTP/2 path has no read timeout.
        drop(stream);
        running.stop();
        assert!(
            settings.len() >= 9 && settings[3] == 0x4,
            "{mode:?}: h2c is on by default, so the server sends SETTINGS: {settings:?}"
        );

        let running = spawn(mode, config().with_http2_prior_knowledge(false));
        let mut stream = connect(running.addr);
        stream.write_all(H2C_PREFACE_AND_SETTINGS).expect("preface");
        let response = read_to_end(&mut stream);
        assert!(
            response.starts_with("HTTP/1.1 501 Not Implemented\r\n"),
            "{mode:?}: with h2c off the preface is refused as HTTP/1.1: {response:?}"
        );
        assert!(
            response.to_ascii_lowercase().contains("connection: close"),
            "{mode:?}: {response:?}"
        );
        assert_eq!(running.calls(), 0, "{mode:?}: no handler for the preface");
        running.stop();
    }
}

#[derive(Debug)]
struct TcpDomainConflict(&'static str);

impl std::fmt::Display for TcpDomainConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for TcpDomainConflict {}

impl fastapi_core::IntoResponse for TcpDomainConflict {
    fn into_response(self) -> Response {
        Response::with_status(fastapi_core::StatusCode::INTERNAL_SERVER_ERROR).body(
            ResponseBody::Bytes(format!("fallback:{}", self.0).into_bytes()),
        )
    }
}

fn build_tcp_exception_app() -> App {
    App::builder()
        .exception_handler::<TcpDomainConflict, _>(|_ctx, err| {
            Response::with_status(fastapi_core::StatusCode::from_u16(409))
                .header("x-tcp-eh", b"domain".to_vec())
                .body(ResponseBody::Bytes(format!("tcp:{}", err.0).into_bytes()))
        })
        .exception_handler::<fastapi_core::PathExtractError, _>(|_ctx, err| {
            Response::with_status(fastapi_core::StatusCode::from_u16(409))
                .header("x-tcp-eh", b"path".to_vec())
                .body(ResponseBody::Bytes(format!("tcp-path:{err}").into_bytes()))
        })
        .get("/eh/fluent", |_ctx, _req| async {
            Err::<&'static str, TcpDomainConflict>(TcpDomainConflict("conflict-1"))
        })
        .route_entry(fastapi_core::RouteEntry::new_boxed(
            fastapi_core::Method::Get,
            "/eh/extract/{id}",
            |ctx, req| {
                Box::pin(async move {
                    match <fastapi_core::Path<i64> as fastapi_core::FromRequest>::from_request(
                        ctx, req,
                    )
                    .await
                    {
                        Ok(p) => {
                            Response::ok().body(ResponseBody::Bytes(p.0.to_string().into_bytes()))
                        }
                        Err(err) => {
                            fastapi_core::app::resolve_exception_or_into_response(ctx, req, err)
                        }
                    }
                })
            },
        ))
        .get("/eh/ok", |_ctx, _req| async { "tcp-ok" })
        .build()
}

#[test]
fn exception_handler_runs_over_real_tcp_for_app_and_handler_paths() {
    for mode in [Mode::App, Mode::AppConcurrent, Mode::Handler] {
        let server = Arc::new(TcpServer::new(
            ServerConfig::new("127.0.0.1:0").with_keep_alive_timeout(Duration::from_secs(5)),
        ));
        let (addr_tx, addr_rx) = mpsc::channel();
        let thread_server = Arc::clone(&server);

        let thread = std::thread::spawn(move || {
            let reactor = create_reactor().expect("reactor");
            let runtime = RuntimeBuilder::current_thread()
                .with_reactor(reactor)
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let cx = Cx::current().expect("runtime Cx");
                let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind");
                addr_tx
                    .send(listener.local_addr().expect("local addr"))
                    .expect("send addr");
                let app = build_tcp_exception_app();
                let _ = match mode {
                    Mode::App => {
                        thread_server
                            .serve_on_app(&cx, listener, Arc::new(app))
                            .await
                    }
                    Mode::AppConcurrent => {
                        thread_server
                            .serve_on_app_concurrent(&cx, listener, Arc::new(app))
                            .await
                    }
                    Mode::Handler => {
                        let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
                        thread_server.serve_on_handler(&cx, listener, handler).await
                    }
                    Mode::Closure => unreachable!(),
                };
            });
        });

        let addr = addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server address");

        for (path, expected_status, expected_body) in [
            ("/eh/fluent", "HTTP/1.1 409 ", "tcp:conflict-1"),
            ("/eh/extract/not-a-number", "HTTP/1.1 409 ", "tcp-path:"),
            ("/eh/ok", "HTTP/1.1 200 OK", "tcp-ok"),
        ] {
            let mut stream = connect(addr);
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            stream.write_all(req.as_bytes()).expect("write request");
            let response = read_to_end(&mut stream);
            assert!(
                response.starts_with(expected_status),
                "{mode:?} {path}: {response:?}"
            );
            assert!(
                response.contains(expected_body),
                "{mode:?} {path}: {response:?}"
            );
        }

        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().expect("server thread join");
    }
}
