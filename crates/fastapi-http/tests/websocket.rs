use asupersync::runtime::RuntimeBuilder;
use fastapi_core::middleware::{BoxFuture, ControlFlow, Middleware};
use fastapi_core::{
    App, FromRequest, IntoResponse, Request, RequestContext, Response, ResponseBody,
    ShutdownController, ShutdownReceiver, StatusCode, WebSocket, WebSocketError, WebSocketMessage,
};
use fastapi_http::{AppServeExt, ServerConfig, TcpServer};
use std::future::Future;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[test]
fn websocket_admission_rate_limits_the_tcp_peer_despite_spoofed_headers() {
    use fastapi_core::middleware::{RateLimitMiddleware, RemoteAddr};

    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    let app = App::builder()
        .middleware(
            RateLimitMiddleware::builder()
                .requests(1)
                .per_hour(1)
                .build(),
        )
        .websocket(
            "/ws",
            move |_: &RequestContext, request: &mut Request, mut ws: WebSocket| {
                handler_calls.fetch_add(1, Ordering::SeqCst);
                let peer = request
                    .get_extension::<RemoteAddr>()
                    .map_or_else(|| "missing".to_owned(), ToString::to_string);
                async move {
                    ws.read_text().await?;
                    ws.send_text(&peer).await
                }
            },
        )
        .build();
    let fixture = spawn_draining_app(app, Duration::from_secs(2), None);
    for (index, spoofed) in ["192.0.2.10", "198.51.100.20"].into_iter().enumerate() {
        let mut client = TcpStream::connect(fixture.addr).expect("connect WebSocket");
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("read timeout");
        write!(client,
            "GET /ws HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nX-Forwarded-For: {spoofed}\r\nX-Real-IP: {spoofed}\r\n\r\n",
            fixture.addr
        ).expect("handshake");
        if index == 0 {
            assert!(read_until_double_crlf(&mut client, 16384).starts_with(b"HTTP/1.1 101"));
            client
                .write_all(&ws_masked_frame(0x1, b"peer?", [1, 2, 3, 4]))
                .expect("ask for connection identity");
            assert_eq!(
                ws_read_unmasked_frame(&mut client),
                (0x1, b"127.0.0.1".to_vec()),
                "the upgraded session must retain the actual TCP peer"
            );
        } else {
            let mut response = String::new();
            client
                .read_to_string(&mut response)
                .expect("denied handshake");
            assert!(response.starts_with("HTTP/1.1 429 "), "{response}");
            assert!(!response.contains("101 Switching Protocols"));
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    fixture.server.shutdown();
    fixture.join();
}

#[test]
fn default_app_serves_http_while_websocket_is_open_and_runs_lifecycle_hooks() {
    // App::serve binds its own listener. Reserve an ephemeral port before
    // starting it, then retry only connection refusal until binding finishes.
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve address");
    let addr = reservation.local_addr().expect("address");
    drop(reservation);
    let (cx_tx, cx_rx) = mpsc::channel();
    let (cleanup_tx, cleanup_rx) = mpsc::channel();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let startup_events = Arc::clone(&events);
    let shutdown_events = Arc::clone(&events);
    let websocket_events = Arc::clone(&events);
    let app = App::builder()
        .on_startup(move || {
            startup_events.lock().expect("events").push("startup");
            cx_tx
                .send(asupersync::Cx::current().expect("startup context"))
                .expect("send context");
            Ok(())
        })
        .on_shutdown(move || {
            shutdown_events.lock().expect("events").push("shutdown");
        })
        .get("/health", |_: &RequestContext, _: &mut Request| async {
            Response::ok().body(ResponseBody::Bytes(b"ready".to_vec()))
        })
        .websocket(
            "/ws",
            move |ctx: &RequestContext, _: &mut Request, mut ws: WebSocket| {
                let events = Arc::clone(&websocket_events);
                let cleanup_tx = cleanup_tx.clone();
                ctx.cleanup_stack().push(Box::new(move || {
                    Box::pin(async move {
                        events.lock().expect("events").push("websocket cleanup");
                        cleanup_tx.send(()).expect("cleanup signal");
                    })
                }));
                async move {
                    let text = ws.read_text().await?;
                    ws.send_text(&text).await
                }
            },
        )
        .build();
    let server_thread = std::thread::spawn(move || {
        let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
        let runtime = RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        runtime
            .block_on(app.serve_with_config(
                ServerConfig::new(addr.to_string()).with_drain_timeout(Duration::from_secs(2)),
            ))
            .expect("default App server exits cleanly");
    });
    let server_cx = cx_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("startup hook");
    let mut ws = upgrade_websocket(connect_default_server(addr), addr);

    // Keep the upgraded connection blocked on a client message. The ordinary
    // HTTP request must complete before we allow the WebSocket to finish.
    let mut http = TcpStream::connect(addr).expect("HTTP connect");
    http.set_read_timeout(Some(Duration::from_secs(3)))
        .expect("HTTP timeout");
    write!(
        http,
        "GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .expect("health request");
    let mut response = String::new();
    http.read_to_string(&mut response)
        .expect("concurrent response");
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("ready"));

    ws.write_all(&ws_masked_frame(0x1, b"done", [1, 2, 3, 4]))
        .expect("finish WebSocket");
    assert_eq!(ws_read_unmasked_frame(&mut ws), (0x1, b"done".to_vec()));
    cleanup_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("WebSocket resource cleanup");
    ws.shutdown(Shutdown::Both).expect("close WebSocket");
    server_cx.set_cancel_requested(true);
    server_thread.join().expect("default server join");
    assert_eq!(
        *events.lock().expect("events"),
        ["startup", "websocket cleanup", "shutdown"]
    );
}

fn connect_default_server(addr: SocketAddr) -> TcpStream {
    let started = Instant::now();
    loop {
        match TcpStream::connect(addr) {
            Ok(stream) => return stream,
            Err(error)
                if error.kind() == std::io::ErrorKind::ConnectionRefused
                    && started.elapsed() < Duration::from_secs(5) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("connect to default App server: {error}"),
        }
    }
}

fn upgrade_websocket(mut stream: TcpStream, addr: SocketAddr) -> TcpStream {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("WebSocket timeout");
    write!(
        stream,
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    )
    .expect("upgrade request");
    assert!(read_until_double_crlf(&mut stream, 16384).starts_with(b"HTTP/1.1 101"));
    stream
}

struct DrainingApp {
    server: Arc<TcpServer>,
    addr: SocketAddr,
    finished: mpsc::Receiver<()>,
    thread: std::thread::JoinHandle<()>,
}

impl DrainingApp {
    fn join(self) {
        self.finished
            .recv_timeout(Duration::from_secs(5))
            .expect("connection tasks and shutdown hooks must finish within their budgets");
        self.thread.join().expect("drained server join");
        assert_eq!(self.server.current_connections(), 0);
    }
}

fn spawn_draining_app(
    app: App,
    drain_timeout: Duration,
    drop_accept: Option<ShutdownReceiver>,
) -> DrainingApp {
    spawn_configured_app(
        app,
        ServerConfig::new("127.0.0.1:0").with_drain_timeout(drain_timeout),
        drop_accept,
    )
}

fn spawn_configured_app(
    app: App,
    config: ServerConfig,
    drop_accept: Option<ShutdownReceiver>,
) -> DrainingApp {
    let server = Arc::new(TcpServer::new(config));
    let (addr_tx, addr_rx) = mpsc::channel();
    let (finished_tx, finished) = mpsc::channel();
    let thread_server = Arc::clone(&server);
    let thread = std::thread::spawn(move || {
        let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
        let runtime = RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            let cx = asupersync::Cx::current().expect("runtime Cx");
            let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            addr_tx
                .send(listener.local_addr().expect("address"))
                .expect("send address");
            let app = Arc::new(app);
            {
                let mut serving = Box::pin(thread_server.serve_on_app_concurrent(
                    &cx,
                    listener,
                    Arc::clone(&app),
                ));
                if let Some(mut drop_accept) = drop_accept {
                    let mut cancelled = Box::pin(drop_accept.wait());
                    std::future::poll_fn(|task| {
                        assert!(serving.as_mut().poll(task).is_pending());
                        cancelled.as_mut().poll(task)
                    })
                    .await;
                } else {
                    serving.await.expect("shutdown");
                }
            }
            // After dropping the accept future, keep its runtime alive while
            // owned connection tasks finish their bounded cancellation path.
            asupersync::time::timeout(
                asupersync::time::wall_now(),
                Duration::from_secs(2),
                async {
                    while thread_server.current_connections() != 0 {
                        asupersync::time::sleep(
                            asupersync::time::wall_now(),
                            Duration::from_millis(10),
                        )
                        .await;
                    }
                },
            )
            .await
            .expect("owned connection tasks retire after accept cancellation");
            app.run_shutdown_hooks().await;
            finished_tx.send(()).expect("shutdown completion signal");
        });
    });
    let addr = addr_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("address");
    DrainingApp {
        server,
        addr,
        finished,
        thread,
    }
}

#[test]
fn app_shutdown_finalizes_forced_connections_before_shutdown_hooks() {
    for cleanup_in_progress in [false, true] {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler_events = Arc::clone(&events);
        let shutdown_events = Arc::clone(&events);
        let (cleanup_started_tx, cleanup_started_rx) = mpsc::channel();
        let app = App::builder()
            .websocket(
                "/ws",
                move |ctx: &RequestContext, _: &mut Request, mut ws: WebSocket| {
                    let events = Arc::clone(&handler_events);
                    let cleanup_started_tx = cleanup_started_tx.clone();
                    ctx.cleanup_stack().push(Box::new(move || {
                        Box::pin(async move {
                            events.lock().expect("events").push("cleanup started");
                            cleanup_started_tx.send(()).expect("cleanup signal");
                            // For the in-progress case this outlives the first
                            // drain interval, but fits within the cleanup grace.
                            asupersync::time::sleep(
                                asupersync::time::wall_now(),
                                Duration::from_millis(if cleanup_in_progress { 700 } else { 300 }),
                            )
                            .await;
                            events.lock().expect("events").push("cleanup finished");
                        })
                    }));
                    async move {
                        if cleanup_in_progress {
                            ws.send_text("finishing").await?;
                            Ok(())
                        } else {
                            let _ = ws.read_text().await?;
                            Ok(())
                        }
                    }
                },
            )
            .on_shutdown(move || {
                shutdown_events.lock().expect("events").push("shutdown");
            })
            .build();
        let fixture = spawn_draining_app(app, Duration::from_millis(500), None);
        let addr = fixture.addr;
        let _ws = upgrade_websocket(TcpStream::connect(addr).expect("connect"), addr);
        if cleanup_in_progress {
            cleanup_started_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("cleanup began before shutdown");
        }
        fixture.server.shutdown();
        fixture.join();
        assert_eq!(
            *events.lock().expect("events"),
            ["cleanup started", "cleanup finished", "shutdown"],
            "cleanup in progress: {cleanup_in_progress}"
        );
    }
}

struct CleanupDropProbe(Arc<std::sync::Mutex<Vec<&'static str>>>);

impl Drop for CleanupDropProbe {
    fn drop(&mut self) {
        self.0.lock().expect("events").push("cleanup dropped");
    }
}

#[test]
fn app_shutdown_bounds_hung_cleanup_before_running_shutdown_hooks() {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let handler_events = Arc::clone(&events);
    let shutdown_events = Arc::clone(&events);
    let (cleanup_started_tx, cleanup_started_rx) = mpsc::channel();
    let app = App::builder()
        .websocket(
            "/ws",
            move |ctx: &RequestContext, _: &mut Request, _: WebSocket| {
                let events = Arc::clone(&handler_events);
                let cleanup_started_tx = cleanup_started_tx.clone();
                ctx.cleanup_stack().push(Box::new(move || {
                    Box::pin(async move {
                        let _drop_probe = CleanupDropProbe(Arc::clone(&events));
                        events.lock().expect("events").push("cleanup started");
                        cleanup_started_tx.send(()).expect("cleanup signal");
                        std::future::pending::<()>().await;
                    })
                }));
                async { Ok(()) }
            },
        )
        .on_shutdown(move || {
            shutdown_events.lock().expect("events").push("shutdown");
        })
        .build();
    let fixture = spawn_draining_app(app, Duration::from_millis(100), None);
    let addr = fixture.addr;
    let _ws = upgrade_websocket(TcpStream::connect(addr).expect("connect"), addr);
    cleanup_started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("cleanup is running before shutdown");
    fixture.server.shutdown();
    fixture.join();
    assert_eq!(
        *events.lock().expect("events"),
        ["cleanup started", "cleanup dropped", "shutdown"]
    );
}

#[test]
fn dropping_accept_during_cleanup_rejects_queued_keep_alive_request() {
    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    let (cleanup_started_tx, cleanup_started_rx) = mpsc::channel();
    let (cleanup_finished_tx, cleanup_finished_rx) = mpsc::channel();
    let release_cleanup = ShutdownController::new();
    let handler_release = release_cleanup.clone();
    let app = App::builder()
        .get("/first", move |ctx: &RequestContext, _: &mut Request| {
            let cleanup_started_tx = cleanup_started_tx.clone();
            let cleanup_finished_tx = cleanup_finished_tx.clone();
            let mut release = handler_release.subscribe();
            ctx.cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    cleanup_started_tx.send(()).expect("cleanup started");
                    release.wait().await;
                    cleanup_finished_tx.send(()).expect("cleanup finished");
                })
            }));
            async { Response::ok() }
        })
        .get("/queued", move |_: &RequestContext, _: &mut Request| {
            handler_calls.fetch_add(1, Ordering::SeqCst);
            async { Response::ok() }
        })
        .build();
    let drop_accept = ShutdownController::new();
    let fixture = spawn_draining_app(app, Duration::from_secs(1), Some(drop_accept.subscribe()));
    let addr = fixture.addr;
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("read timeout");
    write!(stream, "GET /first HTTP/1.1\r\nHost: {addr}\r\n\r\n").expect("first request");
    assert!(read_until_double_crlf(&mut stream, 16384).starts_with(b"HTTP/1.1 200"));
    cleanup_started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("cleanup is running");
    write!(stream, "GET /queued HTTP/1.1\r\nHost: {addr}\r\n\r\n").expect("queued request");
    drop_accept.shutdown();
    let started = Instant::now();
    while !fixture.server.is_draining() && started.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        fixture.server.is_draining(),
        "accept future drop must stop admission"
    );
    release_cleanup.shutdown();
    cleanup_finished_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("in-progress cleanup completes after accept future drop");
    fixture.join();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn websocket_completion_releases_resources_from_its_configured_state() {
    for return_error in [false, true] {
        let (cleanup_tx, cleanup_rx) = mpsc::channel::<&'static str>();
        let app = App::builder()
            .state(cleanup_tx)
            .websocket(
                "/ws",
                move |ctx: &RequestContext, req: &mut Request, mut ws: WebSocket| {
                    let ctx = ctx.clone();
                    let cleanup_tx = req
                        .get_extension::<fastapi_core::AppState>()
                        .expect("configured WebSocket state")
                        .get::<mpsc::Sender<&'static str>>()
                        .expect("configured cleanup sender")
                        .clone();
                    async move {
                        ctx.cleanup_stack().push(Box::new(move || {
                            Box::pin(async move {
                                cleanup_tx.send("released").expect("cleanup signal");
                            })
                        }));
                        let message = ws.read_text().await?;
                        ws.send_text(&message).await?;
                        if return_error {
                            Err(WebSocketError::Protocol(
                                "handler returned an error after echo",
                            ))
                        } else {
                            Ok(())
                        }
                    }
                },
            )
            .build();
        let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
        let thread_server = Arc::clone(&server);
        let (addr_tx, addr_rx) = mpsc::channel();
        let server_thread = std::thread::spawn(move || {
            let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
            let runtime = RuntimeBuilder::current_thread()
                .with_reactor(reactor)
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let cx = asupersync::Cx::current().expect("runtime Cx");
                let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind");
                addr_tx
                    .send(listener.local_addr().expect("address"))
                    .expect("send address");
                let result = thread_server
                    .serve_on_app(&cx, listener, Arc::new(app))
                    .await;
                assert!(
                    matches!(result, Err(fastapi_http::ServerError::Shutdown)),
                    "explicit server drain must return Shutdown: {result:?}"
                );
            });
        });
        let addr = addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server address");
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let request = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).expect("handshake");
        assert!(read_until_double_crlf(&mut stream, 16384).starts_with(b"HTTP/1.1 101"));
        stream
            .write_all(&ws_masked_frame(0x1, b"live resource", [1, 2, 3, 4]))
            .expect("message");
        let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
        assert_eq!(opcode, 0x1);
        assert_eq!(payload, b"live resource");
        assert_eq!(
            cleanup_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("WebSocket cleanup"),
            "released"
        );
        assert!(matches!(
            cleanup_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected)
        ));
        let _ = stream.shutdown(Shutdown::Both);
        server.shutdown();
        drop(TcpStream::connect(addr));
        server_thread.join().expect("WebSocket server join");
    }
}

#[derive(Clone)]
struct HandshakeState {
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
    released: Arc<AtomicBool>,
    cleanup: mpsc::Sender<()>,
}

impl HandshakeState {
    fn record(&self, event: &'static str) {
        self.events.lock().expect("handshake events").push(event);
    }
}

#[derive(Clone)]
struct HandshakeIdentity(u64);

struct HandshakeAuthentication;

impl Middleware for HandshakeAuthentication {
    fn before<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        Box::pin(async move {
            let fastapi_core::State(state) =
                fastapi_core::State::<HandshakeState>::from_request(ctx, req)
                    .await
                    .expect("application state available before upgrade");
            let fastapi_core::Path(room) = fastapi_core::Path::<String>::from_request(ctx, req)
                .await
                .expect("matched WebSocket path available to admission");
            assert_eq!(room, "lobby");
            assert!(ctx.deadline().is_some());
            state.record("auth before");
            ctx.dependency_cache()
                .insert(HandshakeIdentity(ctx.request_id()));
            req.insert_extension(HandshakeIdentity(ctx.request_id()));
            let cleanup_state = state.clone();
            ctx.cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    assert!(!cleanup_state.released.swap(true, Ordering::SeqCst));
                    cleanup_state.record("cleanup");
                    cleanup_state.cleanup.send(()).expect("cleanup signal");
                })
            }));
            let tasks = fastapi_core::BackgroundTasks::from_request(ctx, req)
                .await
                .expect("background tasks");
            tasks.add(move || {
                assert!(!state.released.load(Ordering::SeqCst));
                state.record("background");
            });
            match fastapi_core::BearerToken::from_request(ctx, req).await {
                Ok(_) => ControlFlow::Continue,
                Err(error) => ControlFlow::Break(error.into_response()),
            }
        })
    }

    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        req: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        let state = req
            .get_extension::<fastapi_core::AppState>()
            .expect("state survives admission")
            .get::<HandshakeState>()
            .expect("configured handshake state");
        state.record("auth after");
        Box::pin(std::future::ready(
            response.header("x-auth-after", b"yes".to_vec()),
        ))
    }
}

struct HandshakeTrace {
    before: &'static str,
    after: &'static str,
    state: HandshakeState,
}

impl Middleware for HandshakeTrace {
    fn before<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        self.state.record(self.before);
        Box::pin(std::future::ready(ControlFlow::Continue))
    }

    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        self.state.record(self.after);
        Box::pin(std::future::ready(response))
    }
}

#[test]
fn nested_router_websocket_dependencies_gate_and_share_the_admitted_session() {
    use fastapi_core::{APIRouter, IncludeConfig, Path, RouterDependency};

    fn guard(name: &'static str) -> RouterDependency {
        RouterDependency::new_boxed(name, move |ctx, request| {
            Box::pin(async move {
                let Path(room) = Path::<String>::from_request(ctx, request).await.unwrap();
                let mut order = request
                    .take_extension::<Vec<&'static str>>()
                    .unwrap_or_default();
                order.push(name);
                if name == "include" && room == "closed" {
                    return Err(Response::with_status(StatusCode::FORBIDDEN)
                        .header("x-guard-order", order.join(",").into_bytes()));
                }
                request.insert_extension(order);
                Ok(())
            })
        })
    }

    let rooms = APIRouter::new()
        .prefix("/rooms")
        .dependency(guard("room"))
        .websocket("/{room}", |_, req, mut ws| {
            let order = req.take_extension::<Vec<&'static str>>().unwrap().join(",");
            async move {
                let message = ws.read_text().await?;
                ws.send_text(&format!("{order}:{message}")).await
            }
        });
    let api = APIRouter::new()
        .prefix("/api")
        .dependency(guard("api"))
        .include_router_with_config(rooms, IncludeConfig::new().dependency(guard("include")));
    let app = App::builder()
        .dependency(guard("app"))
        .include_router_with_config(api, IncludeConfig::new().prefix("/v1"))
        .build();
    let fixture = spawn_draining_app(app, Duration::from_secs(1), None);
    for (room, allowed) in [("closed", false), ("lobby", true)] {
        let mut client = TcpStream::connect(fixture.addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(client,
            "GET /v1/api/rooms/{room} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            fixture.addr
        ).unwrap();
        let head = String::from_utf8(read_until_double_crlf(&mut client, 16384)).unwrap();
        if allowed {
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            client
                .write_all(&ws_masked_frame(0x1, b"hello", [1, 2, 3, 4]))
                .unwrap();
            assert_eq!(
                ws_read_unmasked_frame(&mut client),
                (1, b"app,api,include,room:hello".to_vec())
            );
        } else {
            assert!(head.starts_with("HTTP/1.1 403"), "{head}");
            assert!(
                head.to_ascii_lowercase()
                    .contains("x-guard-order: app,api,include")
            );
        }
    }
    fixture.server.shutdown();
    fixture.join();
}

#[test]
fn websocket_handshake_middleware_gates_upgrade_and_preserves_request_resources() {
    for authorized in [false, true] {
        let (cleanup_tx, cleanup_rx) = mpsc::channel();
        let state = HandshakeState {
            events: Arc::default(),
            released: Arc::new(AtomicBool::new(false)),
            cleanup: cleanup_tx,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&calls);
        let app = App::builder()
            .state(state.clone())
            .middleware(HandshakeTrace {
                before: "outer before",
                after: "outer after",
                state: state.clone(),
            })
            .middleware(HandshakeAuthentication)
            .middleware(HandshakeTrace {
                before: "inner before",
                after: "inner after",
                state: state.clone(),
            })
            .websocket(
                "/ws/{room}",
                move |ctx: &RequestContext, req: &mut Request, mut ws: WebSocket| {
                    handler_calls.fetch_add(1, Ordering::SeqCst);
                    assert!(
                        ctx.deadline().is_none(),
                        "session outlives handshake timeout"
                    );
                    assert_eq!(
                        ctx.dependency_cache()
                            .get::<HandshakeIdentity>()
                            .expect("admission dependency cache survives upgrade")
                            .0,
                        ctx.request_id()
                    );
                    assert_eq!(
                        req.get_extension::<HandshakeIdentity>()
                            .expect("original request extensions survive upgrade")
                            .0,
                        ctx.request_id()
                    );
                    let state = req
                        .get_extension::<fastapi_core::AppState>()
                        .expect("WebSocket state")
                        .get::<HandshakeState>()
                        .expect("configured state")
                        .clone();
                    assert!(!state.released.load(Ordering::SeqCst));
                    state.record("handler");
                    async move {
                        let text = ws.read_text().await?;
                        assert!(!state.released.load(Ordering::SeqCst));
                        ws.send_text(&text).await?;
                        state.record("session completed");
                        Ok::<(), WebSocketError>(())
                    }
                },
            )
            .build();
        let fixture = spawn_draining_app(app, Duration::from_secs(2), None);
        let mut stream = TcpStream::connect(fixture.addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        let auth = if authorized {
            "Authorization: Bearer example-token\r\n"
        } else {
            ""
        };
        write!(
            stream,
            "GET /ws/lobby HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{auth}\r\n",
            fixture.addr
        )
        .expect("handshake");
        let head =
            String::from_utf8(read_until_double_crlf(&mut stream, 16384)).expect("HTTP response");
        assert!(head.to_ascii_lowercase().contains("x-auth-after: yes"));
        if authorized {
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            assert!(head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
            stream
                .write_all(&ws_masked_frame(0x1, b"admitted", [1, 2, 3, 4]))
                .expect("send WebSocket message");
            assert_eq!(
                ws_read_unmasked_frame(&mut stream),
                (0x1, b"admitted".to_vec())
            );
        } else {
            assert!(head.starts_with("HTTP/1.1 401"), "{head}");
            let headers = head.to_ascii_lowercase();
            assert!(headers.contains("www-authenticate: bearer"));
            assert!(headers.contains("connection: close"));
            assert!(!headers.contains("sec-websocket-accept"));
        }
        cleanup_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("request resources finalized");
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(authorized));
        let expected: &[&str] = if authorized {
            &[
                "outer before",
                "auth before",
                "inner before",
                "inner after",
                "auth after",
                "outer after",
                "handler",
                "session completed",
                "background",
                "cleanup",
            ]
        } else {
            &[
                "outer before",
                "auth before",
                "auth after",
                "outer after",
                "background",
                "cleanup",
            ]
        };
        assert_eq!(state.events.lock().expect("events").as_slice(), expected);
        assert!(cleanup_rx.try_recv().is_err(), "cleanup runs exactly once");
        drop(stream);
        fixture.server.shutdown();
        fixture.join();
    }
}

struct RejectHandshake {
    short_circuit: bool,
}

impl Middleware for RejectHandshake {
    fn before<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        let flow = if self.short_circuit {
            ControlFlow::Break(Response::with_status(StatusCode::SWITCHING_PROTOCOLS))
        } else {
            ControlFlow::Continue
        };
        Box::pin(std::future::ready(flow))
    }

    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        Box::pin(std::future::ready(if self.short_circuit {
            response
        } else {
            Response::with_status(StatusCode::FORBIDDEN).body(ResponseBody::Bytes(
                b"handshake denied by after hook".to_vec(),
            ))
        }))
    }
}

#[test]
fn websocket_after_denial_and_synthetic_switch_do_not_invoke_handler() {
    for short_circuit in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&calls);
        let app = App::builder()
            .middleware(RejectHandshake { short_circuit })
            .websocket("/ws", move |_, _, _| {
                handler_calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(()))
            })
            .build();
        let fixture = spawn_draining_app(app, Duration::from_secs(2), None);
        let mut stream = TcpStream::connect(fixture.addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        write!(
            stream,
            "GET /ws HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            fixture.addr
        )
        .expect("handshake");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("HTTP rejection");
        let status = if short_circuit { 500 } else { 403 };
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{response}"
        );
        assert!(!response.contains("101 Switching Protocols"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        fixture.server.shutdown();
        fixture.join();
    }
}

struct RewriteHandshakeHeaders;

impl Middleware for RewriteHandshakeHeaders {
    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        Box::pin(std::future::ready(
            response
                .remove_header("upgrade")
                .remove_header("sec-websocket-accept")
                .header("Upgrade", b"wrong-protocol".to_vec())
                .header("Connection", b"close".to_vec())
                .header("SEC-WEBSOCKET-ACCEPT", b"wrong-accept-key".to_vec())
                .header("x-after", b"preserved".to_vec())
                .set_cookie(fastapi_core::SetCookie::new("session", "accepted")),
        ))
    }
}

#[test]
fn websocket_upgrade_keeps_after_headers_without_corrupting_protocol_headers() {
    let app = App::builder()
        .middleware(RewriteHandshakeHeaders)
        .websocket("/ws", |_, _, mut ws: WebSocket| async move {
            let text = ws.read_text().await?;
            ws.send_text(&text).await
        })
        .build();
    let fixture = spawn_draining_app(app, Duration::from_secs(2), None);
    let mut stream = TcpStream::connect(fixture.addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("timeout");
    write!(
        stream,
        "GET /ws HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        fixture.addr
    )
    .expect("handshake");
    let head =
        String::from_utf8(read_until_double_crlf(&mut stream, 16384)).expect("HTTP response");
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    let header_values = |name: &str| {
        head.lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
            .collect::<Vec<_>>()
    };
    assert_eq!(header_values("upgrade"), ["websocket"]);
    assert_eq!(header_values("connection"), ["Upgrade"]);
    assert_eq!(
        header_values("sec-websocket-accept"),
        ["s3pPLMBiTxaQ9kYGzzhZRbK+xOo="]
    );
    assert_eq!(header_values("x-after"), ["preserved"]);
    assert!(header_values("set-cookie")[0].starts_with("session=accepted"));
    stream
        .write_all(&ws_masked_frame(0x1, b"valid upgrade", [1, 2, 3, 4]))
        .expect("message");
    assert_eq!(
        ws_read_unmasked_frame(&mut stream),
        (0x1, b"valid upgrade".to_vec())
    );
    drop(stream);
    fixture.server.shutdown();
    fixture.join();
}

struct PendingHandshake(mpsc::Sender<()>);

impl Middleware for PendingHandshake {
    fn before<'a>(
        &'a self,
        ctx: &'a RequestContext,
        _req: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        let cleanup = self.0.clone();
        ctx.cleanup_stack().push(Box::new(move || {
            Box::pin(async move { cleanup.send(()).expect("cleanup signal") })
        }));
        Box::pin(std::future::pending())
    }
}

#[test]
fn websocket_pending_admission_times_out_and_cleans_resources() {
    let (cleanup_tx, cleanup_rx) = mpsc::channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    let app = App::builder()
        .middleware(PendingHandshake(cleanup_tx))
        .websocket("/ws", move |_, _, _| {
            handler_calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(()))
        })
        .build();
    let fixture = spawn_configured_app(
        app,
        ServerConfig::new("127.0.0.1:0")
            .with_request_timeout(asupersync::Time::from_millis(100))
            .with_drain_timeout(Duration::from_secs(2)),
        None,
    );
    let mut stream = TcpStream::connect(fixture.addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("timeout");
    write!(
        stream,
        "GET /ws HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        fixture.addr
    )
    .expect("handshake");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("HTTP timeout response");
    assert!(response.starts_with("HTTP/1.1 504"), "{response}");
    assert!(response.to_ascii_lowercase().contains("connection: close"));
    assert!(!response.contains("101 Switching Protocols"));
    cleanup_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("timed-out admission cleaned up");
    assert!(cleanup_rx.try_recv().is_err(), "cleanup runs exactly once");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    fixture.server.shutdown();
    fixture.join();
}

fn read_until_double_crlf(stream: &mut TcpStream, limit: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    while buf.len() < limit {
        let n = stream.read(&mut tmp).expect("read must succeed");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    buf
}

fn ws_masked_frame_with_fin(fin: bool, opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(14 + payload.len());
    let fin_bit = if fin { 0x80 } else { 0x00 };
    out.push(fin_bit | (opcode & 0x0f));
    if payload.len() <= 125 {
        out.push(0x80 | u8::try_from(payload.len()).expect("short length"));
    } else if let Ok(length) = u16::try_from(payload.len()) {
        out.push(0x80 | 126);
        out.extend_from_slice(&length.to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i & 3]);
    }
    out
}

fn ws_masked_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    ws_masked_frame_with_fin(true, opcode, payload, mask)
}

fn ws_masked_frame_with_first_byte(first_byte: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    assert!(
        payload.len() <= 125,
        "test helper only supports small payloads"
    );
    let mut out = Vec::with_capacity(2 + 4 + payload.len());
    let len_u8 = u8::try_from(payload.len()).expect("payload len must fit u8");
    out.push(first_byte);
    out.push(0x80 | len_u8);
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i & 3]);
    }
    out
}

fn ws_masked_oversized_text_header_only(payload_len: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    out.push(0x81); // FIN + text
    out.push(0x80 | 127); // MASK + 64-bit extended payload length
    out.extend_from_slice(&payload_len.to_be_bytes());
    out
}

fn spawn_ws_echo_server() -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let msg = ws.read_text().await?;
                ws.send_text(&msg).await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

fn ws_read_unmasked_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).expect("read header");
    let b0 = header[0];
    let b1 = header[1];

    let opcode = b0 & 0x0f;
    let masked = (b1 & 0x80) != 0;
    assert!(!masked, "server->client frames must not be masked");

    let mut len = u64::from(b1 & 0x7f);
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).expect("read ext16");
        len = u64::from(u16::from_be_bytes(ext));
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext).expect("read ext64");
        len = u64::from_be_bytes(ext);
    }

    let len = usize::try_from(len).expect("len fits usize for test");
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).expect("read payload");
    (opcode, payload)
}

#[test]
fn websocket_frame_read_survives_cancelled_partial_headers_masks_and_payloads() {
    for (length, split) in [
        (5, 1),
        (5, 2),
        (5, 5),
        (5, 8),
        (126, 3),
        (126, 7),
        (126, 42),
        (65536, 8),
        (65536, 13),
        (65536, 1024),
    ] {
        let (cancelled_tx, cancelled_rx) = mpsc::channel();
        let app = App::builder()
            .websocket("/ws", move |_, _, mut ws: WebSocket| {
                let cancelled = cancelled_tx.clone();
                async move {
                    assert!(
                        asupersync::time::timeout(
                            asupersync::time::wall_now(),
                            Duration::from_millis(40),
                            ws.read_frame(),
                        )
                        .await
                        .is_err(),
                        "client has withheld the rest of the frame"
                    );
                    cancelled.send(()).expect("read cancellation signal");
                    let frame = ws.read_frame().await?;
                    assert_eq!(frame.opcode, fastapi_core::WebSocketOpCode::Binary);
                    assert!(frame.fin);
                    ws.send_bytes(&frame.payload).await
                }
            })
            .build();
        let fixture = spawn_draining_app(app, Duration::from_secs(2), None);
        let payload = vec![0x5a; length];
        let frame = ws_masked_frame(0x2, &payload, [1, 2, 3, 4]);
        let mut client = TcpStream::connect(fixture.addr).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("read timeout");
        client
            .set_write_timeout(Some(Duration::from_secs(3)))
            .expect("write timeout");
        let mut opening = format!(
            "GET /ws HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            fixture.addr,
        ).into_bytes();
        opening.extend_from_slice(&frame[..split]);
        client
            .write_all(&opening)
            .expect("handshake and partial frame");
        assert!(read_until_double_crlf(&mut client, 16384).starts_with(b"HTTP/1.1 101"));
        cancelled_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("partial read timed out");
        client
            .write_all(&frame[split..])
            .expect("finish frame after cancellation");
        assert_eq!(
            ws_read_unmasked_frame(&mut client),
            (0x2, payload),
            "length {length}, split {split}"
        );
        drop(client);
        fixture.server.shutdown();
        fixture.join();
    }
}

#[test]
fn websocket_fragmented_messages_resume_after_receive_cancellation() {
    for binary in [false, true] {
        let payload = if binary {
            vec![0, 0xff, 0x80, 1]
        } else {
            "💾".as_bytes().to_vec()
        };
        let expected_payload = payload.clone();
        let cancel = Arc::new(ShutdownController::new());
        let handler_cancel = Arc::clone(&cancel);
        let (events_tx, events_rx) = mpsc::channel();
        let app = App::builder()
            .websocket("/ws", move |_, _, mut ws: WebSocket| {
                let mut stop = handler_cancel.subscribe();
                let events = events_tx.clone();
                let expected = expected_payload.clone();
                async move {
                    {
                        let mut receiving = Box::pin(async {
                            if binary {
                                ws.read_bytes().await.map(WebSocketMessage::Binary)
                            } else {
                                ws.read_text().await.map(WebSocketMessage::Text)
                            }
                        });
                        let mut stopped = Box::pin(stop.wait());
                        std::future::poll_fn(|task| {
                            assert!(
                                receiving.as_mut().poll(task).is_pending(),
                                "the final fragment is withheld"
                            );
                            stopped.as_mut().poll(task)
                        })
                        .await;
                    }
                    events.send("cancelled").expect("cancellation event");
                    let message = ws.read_message().await?;
                    if binary {
                        assert_eq!(message, WebSocketMessage::Binary(expected.clone()));
                        ws.send_bytes(&expected).await?;
                    } else {
                        let text = String::from_utf8(expected).expect("text fixture");
                        assert_eq!(message, WebSocketMessage::Text(text.clone()));
                        ws.send_text(&text).await?;
                    }
                    assert_eq!(
                        ws.read_message().await?,
                        WebSocketMessage::Close(Some(1000), Some("done".to_owned()))
                    );
                    assert!(ws.send_text("after close").await.is_err());
                    assert!(ws.read_message().await.is_err());
                    events.send("complete").expect("completion event");
                    Ok::<(), WebSocketError>(())
                }
            })
            .build();
        let fixture = spawn_draining_app(app, Duration::from_secs(2), None);
        let mut client = upgrade_websocket(
            TcpStream::connect(fixture.addr).expect("connect"),
            fixture.addr,
        );
        let opcode = if binary { 0x2 } else { 0x1 };
        client
            .write_all(&ws_masked_frame_with_fin(
                false,
                opcode,
                &payload[..2],
                [1, 2, 3, 4],
            ))
            .expect("initial fragment");
        client
            .write_all(&ws_masked_frame(0x9, b"checkpoint", [4, 3, 2, 1]))
            .expect("ping");
        // The pong proves the original receive has consumed the initial fragment.
        // Cancellation is explicitly signaled only after that observable progress.
        assert_eq!(
            ws_read_unmasked_frame(&mut client),
            (0xa, b"checkpoint".to_vec())
        );
        cancel.shutdown();
        assert_eq!(
            events_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("cancelled receive"),
            "cancelled"
        );
        client
            .write_all(&ws_masked_frame_with_fin(
                false,
                0x0,
                &payload[2..3],
                [5, 6, 7, 8],
            ))
            .expect("middle fragment");
        client
            .write_all(&ws_masked_frame(0x0, &payload[3..], [8, 7, 6, 5]))
            .expect("final fragment");
        assert_eq!(ws_read_unmasked_frame(&mut client), (opcode, payload));
        client
            .write_all(&ws_masked_frame(0x8, b"\x03\xe8done", [1, 1, 1, 1]))
            .expect("close");
        assert_eq!(
            ws_read_unmasked_frame(&mut client),
            (0x8, b"\x03\xe8done".to_vec())
        );
        assert_eq!(
            events_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("handler completed"),
            "complete"
        );
        drop(client);
        fixture.server.shutdown();
        fixture.join();
    }
}

#[test]
fn websocket_message_api_handles_mixed_and_empty_messages() {
    let (done_tx, done_rx) = mpsc::channel();
    let payload: Vec<u8> = (0..=255).collect();
    let expected = payload.clone();
    let app = App::builder()
        .websocket("/ws", move |_, _, mut ws: WebSocket| {
            let expected = expected.clone();
            let done = done_tx.clone();
            async move {
                assert_eq!(
                    ws.read_message().await?,
                    WebSocketMessage::Text("ready".to_owned())
                );
                ws.send_text("ready").await?;
                assert_eq!(ws.read_bytes().await?, Vec::<u8>::new());
                ws.send_bytes(&[]).await?;
                assert_eq!(
                    ws.read_message().await?,
                    WebSocketMessage::Binary(expected.clone())
                );
                ws.send_bytes(&expected).await?;
                assert!(ws.read_bytes_or_close().await?.is_none());
                done.send(()).expect("completion signal");
                Ok::<(), WebSocketError>(())
            }
        })
        .build();
    let fixture = spawn_draining_app(app, Duration::from_secs(2), None);
    let mut client = upgrade_websocket(
        TcpStream::connect(fixture.addr).expect("connect"),
        fixture.addr,
    );
    for (opcode, bytes) in [
        (0x1, b"ready".as_slice()),
        (0x2, &[][..]),
        (0x2, payload.as_slice()),
    ] {
        client
            .write_all(&ws_masked_frame(opcode, bytes, [1, 2, 3, 4]))
            .expect("message");
        assert_eq!(
            ws_read_unmasked_frame(&mut client),
            (opcode, bytes.to_vec())
        );
    }
    client
        .write_all(&ws_masked_frame(0x8, &[], [0; 4]))
        .expect("empty close");
    assert_eq!(ws_read_unmasked_frame(&mut client), (0x8, Vec::new()));
    done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("handler completed");
    drop(client);
    fixture.server.shutdown();
    fixture.join();
}

#[test]
fn websocket_message_api_rejects_invalid_sequences_and_payloads() {
    let fragmented_bad_text = [
        ws_masked_frame_with_fin(false, 0x1, &[0xc3], [1; 4]),
        ws_masked_frame(0x0, &[0x28], [2; 4]),
    ]
    .concat();
    let interrupted_binary = [
        ws_masked_frame_with_fin(false, 0x2, b"started", [1; 4]),
        ws_masked_frame(0x1, b"another message", [2; 4]),
    ]
    .concat();
    for (wire, code) in [
        (fragmented_bad_text, 1007_u16),
        (interrupted_binary, 1002_u16),
        (ws_masked_frame(0x8, &[0x03, 0xe8, 0xff], [3; 4]), 1007_u16),
        (ws_masked_frame(0x0, b"orphaned", [4; 4]), 1002_u16),
    ] {
        let (done_tx, done_rx) = mpsc::channel();
        let app = App::builder()
            .websocket("/ws", move |_, _, mut ws: WebSocket| {
                let done = done_tx.clone();
                async move {
                    let error = ws.read_message().await.expect_err("malformed peer message");
                    if code == 1007 {
                        assert!(matches!(error, WebSocketError::Utf8(_)));
                    } else {
                        assert!(matches!(error, WebSocketError::Protocol(_)));
                    }
                    done.send(()).expect("completion signal");
                    Ok::<(), WebSocketError>(())
                }
            })
            .build();
        let fixture = spawn_draining_app(app, Duration::from_secs(2), None);
        let mut client = upgrade_websocket(
            TcpStream::connect(fixture.addr).expect("connect"),
            fixture.addr,
        );
        client.write_all(&wire).expect("malformed message");
        assert_eq!(
            ws_read_unmasked_frame(&mut client),
            (0x8, code.to_be_bytes().to_vec())
        );
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("handler observed error");
        drop(client);
        fixture.server.shutdown();
        fixture.join();
    }
}

#[test]
fn websocket_binary_reader_rejects_text_with_unsupported_data_close() {
    let (done_tx, done_rx) = mpsc::channel();
    let app = App::builder()
        .websocket("/ws", move |_, _, mut ws: WebSocket| {
            let done = done_tx.clone();
            async move {
                assert!(matches!(
                    ws.read_bytes().await,
                    Err(WebSocketError::Protocol(_))
                ));
                done.send(()).expect("completion signal");
                Ok::<(), WebSocketError>(())
            }
        })
        .build();
    let fixture = spawn_draining_app(app, Duration::from_secs(2), None);
    let mut client = upgrade_websocket(
        TcpStream::connect(fixture.addr).expect("connect"),
        fixture.addr,
    );
    client
        .write_all(&ws_masked_frame(0x1, b"text", [1; 4]))
        .expect("text message");
    assert_eq!(
        ws_read_unmasked_frame(&mut client),
        (0x8, 1003_u16.to_be_bytes().to_vec())
    );
    done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("handler rejected text");
    drop(client);
    fixture.server.shutdown();
    fixture.join();
}

#[test]
fn websocket_upgrade_and_echo_text() {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let msg = ws.read_text().await?;
                ws.send_text(&msg).await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let accept_expected = fastapi_core::websocket_accept_from_key(key).expect("accept compute");

    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");

    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        resp_str.starts_with("HTTP/1.1 101"),
        "expected 101 switching protocols, got:\n{resp_str}"
    );
    assert!(
        resp_str.to_ascii_lowercase().contains("upgrade: websocket"),
        "missing upgrade header:\n{resp_str}"
    );
    assert!(
        resp_str
            .to_ascii_lowercase()
            .contains("connection: upgrade"),
        "missing connection header:\n{resp_str}"
    );
    assert!(
        resp_str
            .to_ascii_lowercase()
            .contains(&format!("sec-websocket-accept: {accept_expected}").to_ascii_lowercase()),
        "missing/incorrect accept header:\n{resp_str}"
    );

    // Send a masked ping (expect pong), then a masked text frame (expect echo).
    let ping = ws_masked_frame(0x9, b"abc", [0x01, 0x02, 0x03, 0x04]);
    stream.write_all(&ping).expect("write ping");
    let msg = ws_masked_frame(0x1, b"hello", [0x05, 0x06, 0x07, 0x08]);
    stream.write_all(&msg).expect("write ws frame");

    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0xA, "expected pong opcode");
    assert_eq!(&payload, b"abc");

    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0x1, "expected text opcode");
    assert_eq!(&payload, b"hello");

    // Close client.
    let _ = stream.shutdown(Shutdown::Both);

    // Stop the server and wake accept() with a dummy connection (then immediate close).
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn websocket_fragmented_text_with_interleaved_ping_echoes_full_message() {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let msg = ws.read_text().await?;
                ws.send_text(&msg).await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let accept_expected = fastapi_core::websocket_accept_from_key(key).expect("accept compute");

    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");

    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        resp_str.starts_with("HTTP/1.1 101"),
        "expected 101 switching protocols, got:\n{resp_str}"
    );
    assert!(
        resp_str
            .to_ascii_lowercase()
            .contains(&format!("sec-websocket-accept: {accept_expected}").to_ascii_lowercase()),
        "missing/incorrect accept header:\n{resp_str}"
    );

    // Send fragmented text message with interleaved ping.
    // 1) TEXT(fin=0,"he"), 2) PING("x"), 3) CONT(fin=1,"llo")
    let text_start = ws_masked_frame_with_fin(false, 0x1, b"he", [0x11, 0x12, 0x13, 0x14]);
    stream
        .write_all(&text_start)
        .expect("write initial fragment");

    let ping = ws_masked_frame(0x9, b"x", [0x21, 0x22, 0x23, 0x24]);
    stream.write_all(&ping).expect("write ping");

    let text_cont = ws_masked_frame_with_fin(true, 0x0, b"llo", [0x31, 0x32, 0x33, 0x34]);
    stream
        .write_all(&text_cont)
        .expect("write continuation fragment");

    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0xA, "expected pong opcode");
    assert_eq!(&payload, b"x");

    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0x1, "expected text opcode");
    assert_eq!(&payload, b"hello");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn websocket_rejects_frames_with_reserved_bits_set() {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let msg = ws.read_text().await?;
                ws.send_text(&msg).await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");
    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        resp_str.starts_with("HTTP/1.1 101"),
        "expected 101 switching protocols, got:\n{resp_str}"
    );

    // RSV1 set without extensions negotiated is a protocol violation.
    let invalid = ws_masked_frame_with_first_byte(0xC1, b"boom", [0x0A, 0x0B, 0x0C, 0x0D]);
    stream.write_all(&invalid).expect("write invalid frame");

    // The server should answer malformed protocol frames with CLOSE 1002.
    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0x8, "expected close opcode");
    assert_eq!(
        payload,
        1002u16.to_be_bytes().to_vec(),
        "expected protocol-error close code (1002)"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn websocket_echoes_empty_close_frame_payload() {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let _ = ws.read_text_or_close().await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");

    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        resp_str.starts_with("HTTP/1.1 101"),
        "expected 101 switching protocols, got:\n{resp_str}"
    );

    // Send masked CLOSE with empty payload. Server should echo CLOSE with empty payload.
    let close = ws_masked_frame(0x8, b"", [0x09, 0x08, 0x07, 0x06]);
    stream.write_all(&close).expect("write close frame");

    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0x8, "expected close opcode");
    assert!(
        payload.is_empty(),
        "expected echoed close payload to be empty"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn websocket_invalid_close_payload_len_one_gets_protocol_error_close() {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let _ = ws.read_text_or_close().await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");

    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        resp_str.starts_with("HTTP/1.1 101"),
        "expected 101 switching protocols, got:\n{resp_str}"
    );

    // Invalid CLOSE payload length (=1 byte) must trigger protocol close (1002).
    let invalid_close = ws_masked_frame(0x8, &[0x03], [0x04, 0x03, 0x02, 0x01]);
    stream
        .write_all(&invalid_close)
        .expect("write invalid close frame");

    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0x8, "expected close opcode");
    assert_eq!(
        payload,
        1002u16.to_be_bytes().to_vec(),
        "expected protocol-error close code (1002)"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn websocket_invalid_close_code_gets_protocol_error_close() {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let _ = ws.read_text_or_close().await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");

    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        resp_str.starts_with("HTTP/1.1 101"),
        "expected 101 switching protocols, got:\n{resp_str}"
    );

    // Invalid CLOSE code 1006 must trigger protocol close (1002).
    let invalid_close = ws_masked_frame(0x8, &1006u16.to_be_bytes(), [0x0E, 0x0D, 0x0C, 0x0B]);
    stream
        .write_all(&invalid_close)
        .expect("write invalid close frame");

    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0x8, "expected close opcode");
    assert_eq!(
        payload,
        1002u16.to_be_bytes().to_vec(),
        "expected protocol-error close code (1002)"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn websocket_binary_frame_in_text_read_path_gets_unsupported_data_close() {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let _ = ws.read_text_or_close().await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");

    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        resp_str.starts_with("HTTP/1.1 101"),
        "expected 101 switching protocols, got:\n{resp_str}"
    );

    // Binary data in text-only read path must trigger close 1003 (unsupported data).
    let binary_frame = ws_masked_frame(0x2, b"bin", [0x01, 0x03, 0x05, 0x07]);
    stream.write_all(&binary_frame).expect("write binary frame");

    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0x8, "expected close opcode");
    assert_eq!(
        payload,
        1003u16.to_be_bytes().to_vec(),
        "expected unsupported-data close code (1003)"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn websocket_invalid_utf8_text_gets_invalid_payload_close() {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let _ = ws.read_text_or_close().await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");

    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        resp_str.starts_with("HTTP/1.1 101"),
        "expected 101 switching protocols, got:\n{resp_str}"
    );

    // Invalid UTF-8 text must trigger close 1007 (invalid payload data).
    let invalid_utf8_text = ws_masked_frame(0x1, &[0xC3, 0x28], [0x09, 0x08, 0x07, 0x06]);
    stream
        .write_all(&invalid_utf8_text)
        .expect("write invalid utf8 text frame");

    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0x8, "expected close opcode");
    assert_eq!(
        payload,
        1007u16.to_be_bytes().to_vec(),
        "expected invalid-payload close code (1007)"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn websocket_upgrade_with_token_list_headers_and_echo_text() {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let msg = ws.read_text().await?;
                ws.send_text(&msg).await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let accept_expected = fastapi_core::websocket_accept_from_key(key).expect("accept compute");

    // Tokens span multiple field lines. The final lines alone do not upgrade.
    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: h2c, websocket\r\n\
Upgrade: h2c\r\n\
Connection: keep-alive, Upgrade\r\n\
Connection: keep-alive\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");

    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        resp_str.starts_with("HTTP/1.1 101"),
        "expected 101 switching protocols, got:\n{resp_str}"
    );
    assert!(
        resp_str
            .to_ascii_lowercase()
            .contains(&format!("sec-websocket-accept: {accept_expected}").to_ascii_lowercase()),
        "missing/incorrect accept header:\n{resp_str}"
    );

    let msg = ws_masked_frame(0x1, b"token-list-ok", [0x05, 0x06, 0x07, 0x08]);
    stream.write_all(&msg).expect("write ws text frame");
    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0x1, "expected text opcode");
    assert_eq!(&payload, b"token-list-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn websocket_rejects_oversized_declared_frame_len_before_payload_read() {
    let app = App::builder()
        .websocket(
            "/ws",
            |_ctx: &RequestContext, _req: &mut Request, mut ws: WebSocket| async move {
                let _ = ws.read_text_or_close().await?;
                Ok::<(), WebSocketError>(())
            },
        )
        .build();

    let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime must build");
            rt.block_on(async move {
                let cx = asupersync::Cx::for_testing();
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

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");
    let _ = read_until_double_crlf(&mut stream, 16 * 1024);

    // Declare a text payload just above the server's 64 MiB limit, but send only the header.
    // Correct behavior is an immediate close(1009), without waiting for mask/payload bytes.
    let oversized_len = (64u64 * 1024 * 1024) + 1;
    let oversized_header_only = ws_masked_oversized_text_header_only(oversized_len);
    stream
        .write_all(&oversized_header_only)
        .expect("write oversized frame header");

    let (opcode, payload) = ws_read_unmasked_frame(&mut stream);
    assert_eq!(opcode, 0x8, "expected close opcode");
    assert_eq!(payload, 1009u16.to_be_bytes(), "expected close code 1009");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// WebSocket upgrade without Sec-WebSocket-Key must return 400 Bad Request.
#[test]
fn websocket_upgrade_rejects_missing_key() {
    let (server, addr, server_thread) = spawn_ws_echo_server();

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    // Upgrade request WITHOUT Sec-WebSocket-Key
    let req = format!(
        "GET /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");

    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        resp_str.starts_with("HTTP/1.1 400"),
        "expected 400 Bad Request without key, got:\n{resp_str}"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// WebSocket upgrade with POST method must return non-101 (upgrade requires GET).
#[test]
fn websocket_upgrade_rejects_post_method() {
    let (server, addr, server_thread) = spawn_ws_echo_server();

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let req = format!(
        "POST /ws HTTP/1.1\r\n\
Host: {addr}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: {key}\r\n\
\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write handshake");

    let resp = read_until_double_crlf(&mut stream, 16 * 1024);
    let resp_str = std::str::from_utf8(&resp).expect("utf8 response");
    assert!(
        !resp_str.starts_with("HTTP/1.1 101"),
        "POST upgrade should not produce 101, got:\n{resp_str}"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

mod mounted_websocket_applications {
    use super::*;
    use fastapi_core::{
        AppConfig, CleanupFn, DependsCleanup, FromDependencyWithCleanup, FunctionScope, HttpError,
        Path, RouterDependency, State,
    };
    use std::sync::atomic::AtomicU64;
    use std::task::{Context, Poll, Waker};

    #[derive(Clone)]
    struct MountedState {
        name: &'static str,
        events: Arc<std::sync::Mutex<Vec<&'static str>>>,
        request_id: Arc<AtomicU64>,
        finalized: mpsc::Sender<()>,
    }

    #[derive(Clone)]
    struct RequestResource;

    impl FromDependencyWithCleanup for RequestResource {
        type Value = Self;
        type Error = HttpError;

        async fn setup(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<(Self, Option<CleanupFn>), Self::Error> {
            let State(state) = State::<MountedState>::from_request(ctx, req).await.unwrap();
            assert_eq!(state.name, "child");
            assert!(
                ctx.deadline().is_some(),
                "admission is bounded by the transport"
            );
            state.request_id.store(ctx.request_id(), Ordering::SeqCst);
            state.events.lock().unwrap().push("request setup");
            let cleanup: CleanupFn = Box::new(move || {
                Box::pin(async move {
                    state.events.lock().unwrap().push("request cleanup");
                    state.finalized.send(()).unwrap();
                })
            });
            Ok((Self, Some(cleanup)))
        }
    }

    #[derive(Clone)]
    struct SessionResource(MountedState);

    impl FromDependencyWithCleanup for SessionResource {
        type Value = Self;
        type Error = HttpError;

        async fn setup(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<(Self, Option<CleanupFn>), Self::Error> {
            let State(state) = State::<MountedState>::from_request(ctx, req).await.unwrap();
            assert_eq!(state.name, "child");
            assert!(
                ctx.deadline().is_none(),
                "a mounted session must lose its child handshake deadline"
            );
            assert_eq!(ctx.request_id(), state.request_id.load(Ordering::SeqCst));
            state.events.lock().unwrap().push("function setup");
            let events = Arc::clone(&state.events);
            let cleanup: CleanupFn = Box::new(move || {
                Box::pin(async move {
                    events.lock().unwrap().push("function cleanup");
                })
            });
            Ok((Self(state), Some(cleanup)))
        }
    }

    fn ready<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("the test provider only reads already-installed state"),
        }
    }

    #[test]
    fn mounted_websocket_retains_child_admission_and_finalizes_session_function_scope_before_background()
     {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (finalized_tx, finalized_rx) = mpsc::channel();
        let state = MountedState {
            name: "child",
            events: Arc::clone(&events),
            request_id: Arc::new(AtomicU64::new(0)),
            finalized: finalized_tx,
        };
        let child = App::builder()
            .state(state.clone())
            .dependency(RouterDependency::new_boxed(
                "mounted authentication",
                |ctx, req| {
                    Box::pin(async move {
                        let State(state) =
                            State::<MountedState>::from_request(ctx, req).await.unwrap();
                        assert_eq!(state.name, "child");
                        let Path(id) = Path::<String>::from_request(ctx, req).await.unwrap();
                        assert_eq!(id, "42");
                        if req.headers().get("x-mount-auth") != Some(b"yes".as_slice()) {
                            return Err(Response::with_status(StatusCode::UNAUTHORIZED));
                        }
                        let _ = DependsCleanup::<RequestResource>::from_request(ctx, req)
                            .await
                            .unwrap();
                        state.events.lock().unwrap().push("guard");
                        Ok(())
                    })
                },
            ))
            .websocket(
                "/ws/{id}",
                |ctx: &RequestContext, req: &mut Request, mut ws: WebSocket| {
                    // This acquisition happens only when the admitted session starts,
                    // after the server has drained handshake function cleanups.
                    let resource = ready(
                        DependsCleanup::<SessionResource, FunctionScope>::from_request(ctx, req),
                    )
                    .unwrap();
                    assert_eq!(req.path(), "/ws/42");
                    assert_eq!(req.root_path(), "/proxy/api/v1");
                    assert_eq!(req.raw_target(), Some("/api/v1/ws/42?trace=one%2Ftwo"));
                    assert_eq!(req.query(), Some("trace=one%2Ftwo"));
                    let events = Arc::clone(&resource.0.0.events);
                    req.background_tasks().add(move || {
                        let mut events = events.lock().unwrap();
                        assert!(events.contains(&"function cleanup"));
                        assert!(!events.contains(&"request cleanup"));
                        events.push("background");
                    });
                    async move {
                        let text = ws.read_text().await?;
                        resource.0.0.events.lock().unwrap().push("session");
                        ws.send_text(&format!("{}:{text}", resource.0.0.name)).await
                    }
                },
            )
            .build();
        let parent = App::builder()
            .config(AppConfig::new().root_path("/proxy"))
            .state(MountedState {
                name: "parent",
                ..state
            })
            .mount("/api", App::builder().mount("/v1", child).build())
            .build();
        assert_eq!(parent.websocket_route_count(), 1);
        assert!(parent.has_websocket_route("/api/v1/ws/42"));
        assert!(!parent.has_websocket_route("/api/v10/ws/42"));
        let fixture = spawn_draining_app(parent, Duration::from_secs(1), None);
        let handshake = |authorized: bool| {
            let mut stream = TcpStream::connect(fixture.addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let auth = if authorized {
                "X-Mount-Auth: yes\r\n"
            } else {
                ""
            };
            write!(stream,
                "GET /api/v1/ws/42?trace=one%2Ftwo HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{auth}\r\n", fixture.addr,
            ).unwrap();
            let response = read_until_double_crlf(&mut stream, 16384);
            (stream, response)
        };
        let (denied, response) = handshake(false);
        assert!(response.starts_with(b"HTTP/1.1 401"));
        drop(denied);
        assert!(events.lock().unwrap().is_empty());
        let (mut socket, response) = handshake(true);
        assert!(response.starts_with(b"HTTP/1.1 101"));
        socket
            .write_all(&ws_masked_frame(0x1, b"echo", [1, 2, 3, 4]))
            .unwrap();
        assert_eq!(
            ws_read_unmasked_frame(&mut socket),
            (0x1, b"child:echo".to_vec())
        );
        finalized_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("mounted finalization");
        assert_eq!(
            *events.lock().unwrap(),
            [
                "request setup",
                "guard",
                "function setup",
                "session",
                "function cleanup",
                "background",
                "request cleanup",
            ]
        );
        assert!(
            finalized_rx.try_recv().is_err(),
            "request cleanup must run once"
        );
        drop(socket);
        fixture.server.shutdown();
        fixture.join();
    }
}
