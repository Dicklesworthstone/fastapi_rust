//! Concurrent shutdown must retire connection work before serving returns.
//!
//! The runtime deliberately remains alive after the serving future completes.
//! Runtime teardown therefore cannot hide leaked sockets, handlers or cleanup.

use asupersync::Cx;
use asupersync::runtime::{RuntimeBuilder, reactor::create_reactor};
use asupersync::signal::{ShutdownController, ShutdownReceiver};
use asupersync::stream::Stream;
use fastapi_core::{Request, RequestContext, Response, ResponseBody};
use fastapi_http::{ServerConfig, TcpServer};
use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::pin::Pin;
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

type Events = Arc<Mutex<Vec<&'static str>>>;

struct DropEvent {
    events: Events,
    name: &'static str,
}

impl Drop for DropEvent {
    fn drop(&mut self) {
        self.events.lock().expect("events").push(self.name);
    }
}

struct StalledBody {
    started: Option<mpsc::SyncSender<()>>,
    events: Events,
}

impl Stream for StalledBody {
    type Item = Vec<u8>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(started) = self.started.take() {
            started.send(()).expect("stream started");
        }
        Poll::Pending
    }
}

impl Drop for StalledBody {
    fn drop(&mut self) {
        self.events.lock().expect("events").push("stream dropped");
    }
}

#[derive(Debug)]
struct ServingFinished {
    result: Result<(), String>,
    active_connections: u64,
}

struct RunningServer {
    server: Arc<TcpServer>,
    addr: SocketAddr,
    finished: mpsc::Receiver<ServingFinished>,
    release_runtime: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RunningServer {
    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .expect("write timeout");
        stream
    }

    fn finish(&self) -> ServingFinished {
        self.finished
            .recv_timeout(Duration::from_secs(3))
            .expect("serving must return within the drain and cleanup budgets")
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.server.shutdown();
        if let Some(release) = self.release_runtime.take() {
            let _ = release.send(());
        }
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            if !std::thread::panicking() {
                result.expect("server thread");
            }
        }
    }
}

fn spawn_server<H, F>(drain_timeout: Duration, handler: H) -> RunningServer
where
    H: Fn(RequestContext, &mut Request) -> F + Send + Sync + 'static,
    F: Future<Output = Response> + Send + 'static,
{
    spawn_server_with_signal(drain_timeout, None, handler)
}

fn spawn_server_with_signal<H, F>(
    drain_timeout: Duration,
    shutdown: Option<ShutdownReceiver>,
    handler: H,
) -> RunningServer
where
    H: Fn(RequestContext, &mut Request) -> F + Send + Sync + 'static,
    F: Future<Output = Response> + Send + 'static,
{
    let config = ServerConfig::new("127.0.0.1:0")
        .with_drain_timeout(drain_timeout)
        .with_request_timeout_secs(60)
        .with_keep_alive_timeout(Duration::from_secs(60));
    let server = Arc::new(TcpServer::new(config));
    let thread_server = Arc::clone(&server);
    let (address_tx, address_rx) = mpsc::sync_channel(1);
    let (finished_tx, finished) = mpsc::sync_channel(1);
    let (release_runtime, release_rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let runtime = RuntimeBuilder::new()
            .worker_threads(2)
            .with_reactor(create_reactor().expect("reactor"))
            .build()
            .expect("runtime");
        let observation = runtime.block_on(async {
            let cx = Cx::current().expect("runtime Cx");
            let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            let mut serving = Box::pin(async {
                match shutdown {
                    Some(shutdown) => thread_server
                        .serve_on_with_shutdown(&cx, listener, shutdown, handler)
                        .await
                        .map(|outcome| {
                            assert!(outcome.is_shutdown(), "expected a shutdown outcome");
                        }),
                    None => {
                        thread_server
                            .serve_on_concurrent(&cx, listener, handler)
                            .await
                    }
                }
                .map_err(|error| error.to_string())
            });
            let mut address_tx = Some(address_tx);
            let result = std::future::poll_fn(|task| {
                let result = serving.as_mut().poll(task);
                // Expose the address only after the serving future has been
                // polled: idle-listener probes must signal an active waiter.
                if let Some(address_tx) = address_tx.take() {
                    address_tx.send(address).expect("address receiver");
                }
                result
            })
            .await;
            ServingFinished {
                result,
                active_connections: thread_server.current_connections(),
            }
        });
        finished_tx.send(observation).expect("result receiver");
        // Keep the runtime and its sockets alive until after the assertions.
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        drop(runtime);
    });
    RunningServer {
        server,
        addr: address_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server address"),
        finished,
        release_runtime: Some(release_runtime),
        thread: Some(thread),
    }
}

fn request(stream: &mut TcpStream) {
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .expect("request");
}

fn register_cleanup(ctx: &RequestContext, events: Events, hang: bool) {
    ctx.cleanup_stack().push(Box::new(move || {
        Box::pin(async move {
            events.lock().expect("events").push("cleanup");
            if hang {
                let _drop = DropEvent {
                    events,
                    name: "cleanup dropped",
                };
                std::future::pending::<()>().await;
            }
        })
    }));
}

fn assert_retired(observation: &ServingFinished) {
    assert!(observation.result.is_ok(), "{observation:?}");
    assert_eq!(
        observation.active_connections, 0,
        "serving returned with connection tasks still owning sockets"
    );
}

fn read_closed(stream: &mut TcpStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Err(error) = stream.read_to_end(&mut bytes) {
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof
            ),
            "connection must close before serving returns: {error}"
        );
    }
    bytes
}

fn read_response(stream: &mut TcpStream) -> Vec<u8> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).expect("response head");
        head.push(byte[0]);
        assert!(head.len() < 4096, "bounded response head");
    }
    let length = std::str::from_utf8(&head)
        .expect("response header text")
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().expect("content length"))
        })
        .expect("content-length response");
    let mut body = vec![0; length];
    stream.read_exact(&mut body).expect("response body");
    body
}

#[test]
fn concurrent_shutdown_closes_idle_keep_alive_before_return() {
    idle_keep_alive_shutdown(false);
}

#[test]
fn signaled_shutdown_closes_idle_keep_alive_before_return() {
    idle_keep_alive_shutdown(true);
}

fn idle_keep_alive_shutdown(external_signal: bool) {
    let shutdown = ShutdownController::new();
    let receiver = external_signal.then(|| shutdown.subscribe());
    let running = spawn_server_with_signal(Duration::from_millis(80), receiver, |_, _| async {
        Response::ok().body(ResponseBody::Bytes(b"ready".to_vec()))
    });
    let mut stream = running.connect();
    request(&mut stream);
    assert_eq!(read_response(&mut stream), b"ready");
    assert_eq!(running.server.current_connections(), 1);

    if external_signal {
        shutdown.shutdown();
    } else {
        running.server.shutdown();
    }
    assert_retired(&running.finish());
    assert!(read_closed(&mut stream).is_empty());
}

#[test]
fn signaled_shutdown_wakes_idle_listener_without_a_client() {
    let shutdown = ShutdownController::new();
    let running = spawn_server_with_signal(
        Duration::from_millis(80),
        Some(shutdown.subscribe()),
        |_, _| async { panic!("idle listener must not invoke the handler") },
    );

    // The harness reports readiness after the serving future is first polled,
    // so this signals an idle listener rather than a not-yet-started server.
    shutdown.shutdown();
    assert_retired(&running.finish());
}

#[test]
fn concurrent_shutdown_drops_handler_before_exactly_once_cleanup() {
    pending_handler_shutdown(false, false);
}

#[test]
fn concurrent_shutdown_bounds_cleanup_that_never_finishes() {
    pending_handler_shutdown(true, false);
}

#[test]
fn signaled_shutdown_drops_handler_before_exactly_once_cleanup() {
    pending_handler_shutdown(false, true);
}

#[test]
fn signaled_shutdown_bounds_cleanup_that_never_finishes() {
    pending_handler_shutdown(true, true);
}

fn pending_handler_shutdown(hang_cleanup: bool, external_signal: bool) {
    let events = Events::default();
    let handler_events = Arc::clone(&events);
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let shutdown = ShutdownController::new();
    let receiver = external_signal.then(|| shutdown.subscribe());
    let running = spawn_server_with_signal(Duration::from_millis(80), receiver, move |ctx, _| {
        let events = Arc::clone(&handler_events);
        let started = started_tx.clone();
        register_cleanup(&ctx, Arc::clone(&events), hang_cleanup);
        async move {
            let _drop = DropEvent {
                events,
                name: "handler dropped",
            };
            started.send(()).expect("handler started");
            std::future::pending::<Response>().await
        }
    });
    let mut stream = running.connect();
    request(&mut stream);
    started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("handler must be running");

    let shutdown_at = Instant::now();
    if external_signal {
        shutdown.shutdown();
    } else {
        running.server.shutdown();
    }
    assert_retired(&running.finish());
    assert!(shutdown_at.elapsed() < Duration::from_secs(3));
    assert_eq!(
        *events.lock().expect("events"),
        if hang_cleanup {
            vec!["handler dropped", "cleanup", "cleanup dropped"]
        } else {
            vec!["handler dropped", "cleanup"]
        }
    );
    assert!(read_closed(&mut stream).is_empty());
}

#[test]
fn concurrent_shutdown_drops_response_stream_before_cleanup() {
    stalled_response_shutdown(false);
}

#[test]
fn signaled_shutdown_drops_response_stream_before_cleanup() {
    stalled_response_shutdown(true);
}

fn stalled_response_shutdown(external_signal: bool) {
    let events = Events::default();
    let handler_events = Arc::clone(&events);
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let shutdown = ShutdownController::new();
    let receiver = external_signal.then(|| shutdown.subscribe());
    let running = spawn_server_with_signal(Duration::from_millis(80), receiver, move |ctx, _| {
        register_cleanup(&ctx, Arc::clone(&handler_events), false);
        std::future::ready(Response::ok().body(ResponseBody::stream(StalledBody {
            started: Some(started_tx.clone()),
            events: Arc::clone(&handler_events),
        })))
    });
    let mut stream = running.connect();
    request(&mut stream);
    started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("response stream must be running");

    if external_signal {
        shutdown.shutdown();
    } else {
        running.server.shutdown();
    }
    assert_retired(&running.finish());
    assert_eq!(
        *events.lock().expect("events"),
        ["stream dropped", "cleanup"]
    );
    assert!(read_closed(&mut stream).starts_with(b"HTTP/1.1 200"));
}

#[test]
fn concurrent_shutdown_drops_pending_background_before_cleanup() {
    let events = Events::default();
    let handler_events = Arc::clone(&events);
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let running = spawn_server(Duration::from_millis(80), move |ctx, request| {
        register_cleanup(&ctx, Arc::clone(&handler_events), false);
        let tasks = fastapi_core::BackgroundTasks::new();
        let started = started_tx.clone();
        let events = Arc::clone(&handler_events);
        tasks.add_async(async move {
            let _drop = DropEvent {
                events,
                name: "background dropped",
            };
            started.send(()).expect("background started");
            std::future::pending::<()>().await;
        });
        request.insert_extension(tasks);
        std::future::ready(Response::ok().body(ResponseBody::Bytes(b"ready".to_vec())))
    });
    let mut stream = running.connect();
    request(&mut stream);
    assert_eq!(read_response(&mut stream), b"ready");
    started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("background task must be running");

    running.server.shutdown();
    assert_retired(&running.finish());
    assert_eq!(
        *events.lock().expect("events"),
        ["background dropped", "cleanup"]
    );
    assert!(read_closed(&mut stream).is_empty());
}

#[test]
fn concurrent_shutdown_preserves_in_grace_response_and_cleanup() {
    in_grace_shutdown(false);
}

#[test]
fn signaled_shutdown_preserves_in_grace_response_and_cleanup() {
    in_grace_shutdown(true);
}

fn in_grace_shutdown(external_signal: bool) {
    let events = Events::default();
    let handler_events = Arc::clone(&events);
    let release = Arc::new(ShutdownController::new());
    let handler_release = Arc::clone(&release);
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let shutdown = ShutdownController::new();
    let receiver = external_signal.then(|| shutdown.subscribe());
    let running = spawn_server_with_signal(Duration::from_secs(1), receiver, move |ctx, _| {
        register_cleanup(&ctx, Arc::clone(&handler_events), false);
        let mut receiver = handler_release.subscribe();
        let started = started_tx.clone();
        async move {
            started.send(()).expect("handler started");
            receiver.wait().await;
            Response::ok().body(ResponseBody::Bytes(b"finished in grace".to_vec()))
        }
    });
    let mut stream = running.connect();
    request(&mut stream);
    started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("handler must be running");

    if external_signal {
        shutdown.shutdown();
    } else {
        running.server.shutdown();
    }
    let drain_deadline = Instant::now() + Duration::from_secs(3);
    while !running.server.is_draining() {
        assert!(
            Instant::now() < drain_deadline,
            "shutdown signal was not observed"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    release.shutdown();
    assert_eq!(read_response(&mut stream), b"finished in grace");
    assert_retired(&running.finish());
    assert_eq!(*events.lock().expect("events"), ["cleanup"]);
    assert!(read_closed(&mut stream).is_empty());
}

#[test]
fn concurrent_shutdown_preserves_cleanup_already_in_progress() {
    let events = Events::default();
    let handler_events = Arc::clone(&events);
    let release = Arc::new(ShutdownController::new());
    let handler_release = Arc::clone(&release);
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let running = spawn_server(Duration::from_millis(300), move |ctx, _| {
        let events = Arc::clone(&handler_events);
        let mut release = handler_release.subscribe();
        let started = started_tx.clone();
        ctx.cleanup_stack().push(Box::new(move || {
            Box::pin(async move {
                events.lock().expect("events").push("cleanup started");
                started.send(()).expect("cleanup started");
                release.wait().await;
                events.lock().expect("events").push("cleanup completed");
            })
        }));
        std::future::ready(Response::ok().body(ResponseBody::Bytes(b"ready".to_vec())))
    });
    let mut stream = running.connect();
    request(&mut stream);
    assert_eq!(read_response(&mut stream), b"ready");
    started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("cleanup must be running");

    running.server.shutdown();
    // Release after the first grace period, inside the separate cleanup budget.
    std::thread::sleep(Duration::from_millis(450));
    release.shutdown();
    assert_retired(&running.finish());
    assert_eq!(
        *events.lock().expect("events"),
        ["cleanup started", "cleanup completed"]
    );
    assert!(read_closed(&mut stream).is_empty());
}
