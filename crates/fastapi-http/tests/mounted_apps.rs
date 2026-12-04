//! Mounted application deadlines, streamed uploads, and scope restoration over TCP.

use asupersync::runtime::{RuntimeBuilder, reactor::create_reactor};
use asupersync::stream::Stream;
use asupersync::{Cx, Time};
use fastapi_core::routing::UrlRegistry;
use fastapi_core::{
    App, AppConfig, AppState, Body, BoxFuture, ControlFlow, Depends, ExceptionHandlers,
    FromDependency, FromRequest, HttpError, IntoResponse, Json, Method, Middleware, PathParams,
    Request, RequestContext, Response, ResponseBody, RouteEntry, State, StatusCode, WebSocket,
};
use fastapi_http::{ServerConfig, TcpServer};
use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Probe {
    events: Arc<Mutex<Vec<String>>>,
    deadlines: Arc<Mutex<HashMap<&'static str, Time>>>,
    entered: mpsc::Sender<()>,
    cleaned: mpsc::Sender<()>,
}

impl Probe {
    fn new() -> (Self, mpsc::Receiver<()>, mpsc::Receiver<()>) {
        let (entered_tx, entered) = mpsc::channel();
        let (cleaned_tx, cleaned) = mpsc::channel();
        (
            Self {
                events: Arc::default(),
                deadlines: Arc::default(),
                entered: entered_tx,
                cleaned: cleaned_tx,
            },
            entered,
            cleaned,
        )
    }

    fn record(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

#[derive(Clone)]
struct Provider(String);

impl FromDependency for Provider {
    type Error = HttpError;

    async fn from_dependency(
        context: &RequestContext,
        request: &mut Request,
    ) -> Result<Self, Self::Error> {
        let State(value) = State::<String>::from_request(context, request)
            .await
            .map_err(|_| HttpError::internal())?;
        Ok(Self(value))
    }
}

struct Services {
    path: String,
    root: String,
    state: String,
    target: Option<String>,
    query: Option<String>,
    params: Option<Vec<(String, String)>>,
    exceptions: Arc<ExceptionHandlers>,
    urls: Arc<UrlRegistry>,
}

#[derive(Default)]
struct Snapshots(HashMap<&'static str, Services>);

struct ObserveScope {
    label: &'static str,
    path: &'static str,
    root: &'static str,
    limit: usize,
    probe: Probe,
}

impl Middleware for ObserveScope {
    fn before<'a>(
        &'a self,
        context: &'a RequestContext,
        request: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        Box::pin(async move {
            let State(state) = State::<String>::from_request(context, request)
                .await
                .unwrap();
            let provider = Depends::<Provider>::from_request(context, request)
                .await
                .unwrap();
            assert_eq!(state, self.label);
            assert_eq!(
                provider.0.0, self.label,
                "dependency cache crossed an app scope"
            );
            assert_eq!(request.path(), self.path);
            assert_eq!(request.root_path(), self.root);
            assert_eq!(context.max_body_size(), self.limit);
            self.probe.deadlines.lock().unwrap().insert(
                self.label,
                context
                    .deadline()
                    .expect("transport must publish a deadline"),
            );
            let snapshot = Services {
                path: request.path().to_owned(),
                root: request.root_path().to_owned(),
                state,
                target: request.raw_target().map(str::to_owned),
                query: request.query().map(str::to_owned),
                params: request
                    .get_extension::<PathParams>()
                    .map(|params| params.0.clone()),
                exceptions: Arc::clone(request.get_extension::<Arc<ExceptionHandlers>>().unwrap()),
                urls: Arc::clone(request.get_extension::<Arc<UrlRegistry>>().unwrap()),
            };
            if request.get_extension::<Snapshots>().is_none() {
                request.insert_extension(Snapshots::default());
            }
            request
                .get_extension_mut::<Snapshots>()
                .unwrap()
                .0
                .insert(self.label, snapshot);
            self.probe.record(format!("{} before", self.label));

            let label = self.label;
            let function = self.probe.clone();
            context.function_cleanup_stack().push(Box::new(move || {
                Box::pin(async move { function.record(format!("{label} function cleanup")) })
            }));
            let cleanup = self.probe.clone();
            context.cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    cleanup.record(format!("{label} request cleanup"));
                    if label == "parent" {
                        cleanup.cleaned.send(()).unwrap();
                    }
                })
            }));
            if label == "child" {
                self.probe.entered.send(()).unwrap();
            }
            ControlFlow::Continue
        })
    }

    fn after<'a>(
        &'a self,
        _context: &'a RequestContext,
        request: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        // Mounted function resources remain available to every enclosing
        // application's after-middleware, as promised by the upstream contract.
        assert!(
            !self
                .probe
                .events()
                .iter()
                .any(|event| event.ends_with("function cleanup"))
        );
        let snapshots = request.get_extension::<Snapshots>().unwrap();
        let expected = &snapshots.0[self.label];
        assert_eq!(request.path(), expected.path);
        assert_eq!(request.root_path(), expected.root);
        assert_eq!(request.raw_target(), expected.target.as_deref());
        assert_eq!(request.query(), expected.query.as_deref());
        assert_eq!(
            request
                .get_extension::<AppState>()
                .unwrap()
                .get::<String>()
                .unwrap(),
            &expected.state
        );
        assert_eq!(
            request
                .get_extension::<PathParams>()
                .map(|params| &params.0),
            expected.params.as_ref()
        );
        assert!(Arc::ptr_eq(
            request.get_extension::<Arc<ExceptionHandlers>>().unwrap(),
            &expected.exceptions
        ));
        assert!(Arc::ptr_eq(
            request.get_extension::<Arc<UrlRegistry>>().unwrap(),
            &expected.urls
        ));
        self.probe.record(format!("{} after", self.label));
        Box::pin(std::future::ready(
            response.header(format!("x-restored-{}", self.label), b"yes".to_vec()),
        ))
    }
}

struct Fixture {
    server: Arc<TcpServer>,
    address: SocketAddr,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone, Copy)]
enum ServeMode {
    App,
    Handler,
    ConcurrentApp,
}

impl Fixture {
    fn spawn(app: App, handler_mode: bool) -> Self {
        Self::spawn_mode(
            app,
            if handler_mode {
                ServeMode::Handler
            } else {
                ServeMode::App
            },
        )
    }

    fn spawn_mode(app: App, mode: ServeMode) -> Self {
        let server = Arc::new(TcpServer::new(
            ServerConfig::new("127.0.0.1:0")
                .with_request_timeout_secs(5)
                .with_body_streaming_threshold(0)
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
                let app = Arc::new(app);
                match mode {
                    ServeMode::App => {
                        let _ = thread_server.serve_on_app(&context, listener, app).await;
                    }
                    ServeMode::Handler => {
                        let _ = thread_server
                            .serve_on_handler(&context, listener, app)
                            .await;
                    }
                    ServeMode::ConcurrentApp => {
                        let _ = thread_server
                            .serve_on_app_concurrent(&context, listener, app)
                            .await;
                    }
                }
            });
        });
        Self {
            server,
            address: address_rx.recv_timeout(CLIENT_TIMEOUT).unwrap(),
            thread: Some(thread),
        }
    }

    fn request(&self, path: &str, upload: Option<(&[u8], &mpsc::Receiver<()>)>) -> WireResponse {
        let mut client = TcpStream::connect(self.address).unwrap();
        client.set_read_timeout(Some(CLIENT_TIMEOUT)).unwrap();
        client.set_write_timeout(Some(CLIENT_TIMEOUT)).unwrap();
        if let Some((body, entered)) = upload {
            write!(client, "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
            // The child must be admitted before the first payload byte arrives.
            entered
                .recv_timeout(CLIENT_TIMEOUT)
                .expect("child body admission");
            let mut frame = format!("{:x}\r\n", body.len()).into_bytes();
            frame.extend_from_slice(body);
            frame.extend_from_slice(b"\r\n0\r\n\r\n");
            client.write_all(&frame).unwrap();
        } else {
            write!(
                client,
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        }
        WireResponse::read(&mut client)
    }

    fn websocket_request(&self, path: &str, admitted: &mpsc::Receiver<()>) -> WireResponse {
        let mut client = TcpStream::connect(self.address).unwrap();
        client.set_read_timeout(Some(CLIENT_TIMEOUT)).unwrap();
        client.set_write_timeout(Some(CLIENT_TIMEOUT)).unwrap();
        write!(client, "GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").unwrap();
        admitted
            .recv_timeout(CLIENT_TIMEOUT)
            .expect("terminal 101 reached child after-middleware");
        WireResponse::read(&mut client)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.shutdown();
        drop(TcpStream::connect(self.address));
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }
}

struct WireResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl WireResponse {
    fn read(client: &mut TcpStream) -> Self {
        let mut wire = Vec::new();
        if let Err(error) = client.read_to_end(&mut wire) {
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        }
        Self::parse(&wire)
    }

    fn parse(wire: &[u8]) -> Self {
        let split = wire
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .expect("HTTP response head");
        let head = std::str::from_utf8(&wire[..split]).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let headers: HashMap<_, _> = lines
            .map(|line| {
                let (name, value) = line.split_once(':').unwrap();
                (name.to_ascii_lowercase(), value.trim().to_owned())
            })
            .collect();
        let mut bytes = &wire[split + 4..];
        let mut body = Vec::new();
        if headers
            .get("transfer-encoding")
            .is_some_and(|value| value == "chunked")
        {
            loop {
                let end = bytes
                    .windows(2)
                    .position(|part| part == b"\r\n")
                    .expect("chunk size");
                let length =
                    usize::from_str_radix(std::str::from_utf8(&bytes[..end]).unwrap(), 16).unwrap();
                bytes = &bytes[end + 2..];
                assert!(bytes.len() >= length + 2);
                body.extend_from_slice(&bytes[..length]);
                assert_eq!(&bytes[length..length + 2], b"\r\n");
                bytes = &bytes[length + 2..];
                if length == 0 {
                    assert!(bytes.is_empty());
                    break;
                }
            }
        } else {
            body.extend_from_slice(bytes);
            if let Some(length) = headers.get("content-length") {
                assert_eq!(body.len(), length.parse::<usize>().unwrap());
            }
        }
        Self {
            status,
            headers,
            body,
        }
    }
}

struct PendingHandler(Probe);

impl Future for PendingHandler {
    type Output = Response;

    fn poll(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<Response> {
        Poll::Pending
    }
}

impl Drop for PendingHandler {
    fn drop(&mut self) {
        self.0.record("handler dropped");
    }
}

#[test]
fn mounted_timeouts_use_the_shorter_app_policy_and_discard_abandoned_work() {
    for handler_mode in [false, true] {
        for (parent_ms, child_ms) in [(3_000, 120), (120, 3_000)] {
            let (probe, _entered, cleaned) = Probe::new();
            let handler_probe = probe.clone();
            let child = App::builder()
                .config(
                    AppConfig::new()
                        .request_timeout_ms(child_ms)
                        .max_body_size(128),
                )
                .state("child".to_owned())
                .middleware(ObserveScope {
                    label: "child",
                    path: "/pending",
                    root: "/gateway/api",
                    limit: 128,
                    probe: probe.clone(),
                })
                .get(
                    "/pending",
                    move |_: &RequestContext, request: &mut Request| {
                        let background = handler_probe.clone();
                        request
                            .background_tasks()
                            .add(move || background.record("background"));
                        PendingHandler(handler_probe.clone())
                    },
                )
                .build();
            let parent = App::builder()
                .config(
                    AppConfig::new()
                        .root_path("/gateway")
                        .request_timeout_ms(parent_ms)
                        .max_body_size(128),
                )
                .state("parent".to_owned())
                .middleware(ObserveScope {
                    label: "parent",
                    path: "/api/pending",
                    root: "/gateway",
                    limit: 128,
                    probe: probe.clone(),
                })
                .mount("/api", child)
                .build();
            let fixture = Fixture::spawn(parent, handler_mode);
            let started = Instant::now();
            let response = fixture.request("/api/pending?source=mount", None);
            let elapsed = started.elapsed();
            assert_eq!(response.status, 504);
            assert!(
                elapsed >= Duration::from_millis(70),
                "deadline fired immediately: {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "shorter policy was ignored: {elapsed:?}"
            );
            cleaned
                .recv_timeout(CLIENT_TIMEOUT)
                .expect("timed-out mount cleanup");
            let deadlines = probe.deadlines.lock().unwrap();
            assert!(deadlines["child"] <= deadlines["parent"]);
            if child_ms < parent_ms {
                assert!(deadlines["child"] + Duration::from_secs(1) < deadlines["parent"]);
                assert_eq!(
                    response
                        .headers
                        .get("x-restored-parent")
                        .map(String::as_str),
                    Some("yes")
                );
            } else {
                assert_eq!(deadlines["child"], deadlines["parent"]);
            }
            drop(deadlines);
            let events = probe.events();
            assert!(!events.iter().any(|event| event == "background"));
            let dropped = events
                .iter()
                .position(|event| event == "handler dropped")
                .unwrap();
            for label in ["child", "parent"] {
                for scope in ["function", "request"] {
                    let name = format!("{label} {scope} cleanup");
                    assert_eq!(events.iter().filter(|event| **event == name).count(), 1);
                    assert!(dropped < events.iter().position(|event| *event == name).unwrap());
                }
            }
        }
    }
}

struct EchoBody {
    bytes: Option<Vec<u8>>,
    probe: Probe,
}

impl Stream for EchoBody {
    type Item = Vec<u8>;

    fn poll_next(mut self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<Option<Vec<u8>>> {
        let events = self.probe.events();
        assert!(
            !events
                .iter()
                .any(|event| event.ends_with("request cleanup"))
        );
        for label in ["child", "middle", "parent"] {
            assert!(events.contains(&format!("{label} function cleanup")));
        }
        if self.bytes.is_some() {
            self.probe.record("body");
        }
        Poll::Ready(self.bytes.take())
    }
}

impl Drop for EchoBody {
    fn drop(&mut self) {
        self.probe.record("producer dropped");
    }
}

fn nested_application(probe: &Probe, limits: [usize; 3]) -> App {
    let handler_probe = probe.clone();
    let child = App::builder()
        .config(
            AppConfig::new()
                .root_path("/standalone")
                .max_body_size(limits[2]),
        )
        .state("child".to_owned())
        .middleware(ObserveScope {
            label: "child",
            path: "/echo/7",
            root: "/gateway/api/v2",
            limit: *limits.iter().min().unwrap(),
            probe: probe.clone(),
        })
        .route_entry(RouteEntry::new_boxed(
            Method::Post,
            "/echo/{id}",
            move |context, request| {
                let probe = handler_probe.clone();
                Box::pin(async move {
                    assert!(matches!(request.body(), Body::Stream { .. }));
                    let State(state) = State::<String>::from_request(context, request)
                        .await
                        .unwrap();
                    let provider = Depends::<Provider>::from_request(context, request)
                        .await
                        .unwrap();
                    assert_eq!(provider.0.0, state);
                    assert_eq!(request.raw_target(), Some("/api/v2/echo/7?token=a%2Fb"));
                    assert_eq!(request.query(), Some("token=a%2Fb"));
                    let prefix = format!("{state}|{}|{}|7|", request.path(), request.root_path());
                    let body = match Json::<String>::from_request(context, request).await {
                        Ok(Json(body)) => body,
                        Err(error) => return error.into_response_with_context(context, request),
                    };
                    let background = probe.clone();
                    request
                        .background_tasks()
                        .add(move || background.record("background"));
                    Response::ok().body(ResponseBody::stream(EchoBody {
                        bytes: Some(format!("{prefix}{body}").into_bytes()),
                        probe,
                    }))
                })
            },
        ))
        .build();
    let middle = App::builder()
        .config(AppConfig::new().max_body_size(limits[1]))
        .state("middle".to_owned())
        .middleware(ObserveScope {
            label: "middle",
            path: "/v2/echo/7",
            root: "/gateway/api",
            limit: limits[0].min(limits[1]),
            probe: probe.clone(),
        })
        .mount("/v2", child)
        .build();
    App::builder()
        .config(
            AppConfig::new()
                .root_path("/gateway")
                .max_body_size(limits[0]),
        )
        .state("parent".to_owned())
        .middleware(ObserveScope {
            label: "parent",
            path: "/api/v2/echo/7",
            root: "/gateway",
            limit: limits[0],
            probe: probe.clone(),
        })
        .mount("/api", middle)
        .build()
}

#[test]
fn nested_mounts_read_streamed_bodies_with_child_services_and_restore_outer_services() {
    for handler_mode in [false, true] {
        let (probe, entered, cleaned) = Probe::new();
        let fixture = Fixture::spawn(nested_application(&probe, [128, 96, 64]), handler_mode);
        let response = fixture.request(
            "/api/v2/echo/7?token=a%2Fb",
            Some((br#""nested body""#, &entered)),
        );
        assert_eq!(response.status, 200);
        assert_eq!(
            response.body,
            b"child|/echo/7|/gateway/api/v2|7|nested body"
        );
        for label in ["child", "middle", "parent"] {
            assert_eq!(
                response
                    .headers
                    .get(&format!("x-restored-{label}"))
                    .map(String::as_str),
                Some("yes")
            );
        }
        cleaned
            .recv_timeout(CLIENT_TIMEOUT)
            .expect("nested request cleanup");
        let events = probe.events();
        let index = |name: &str| events.iter().position(|event| event == name).unwrap();
        assert!(index("child after") < index("middle after"));
        assert!(index("middle after") < index("parent after"));
        assert!(index("parent after") < index("child function cleanup"));
        assert!(index("child function cleanup") < index("middle function cleanup"));
        assert!(index("middle function cleanup") < index("parent function cleanup"));
        assert!(index("parent function cleanup") < index("body"));
        assert!(index("body") < index("producer dropped"));
        assert!(index("producer dropped") < index("background"));
        assert!(index("background") < index("child request cleanup"));
        assert!(index("child request cleanup") < index("middle request cleanup"));
        assert!(index("middle request cleanup") < index("parent request cleanup"));
    }
}

#[test]
fn nested_chunked_uploads_keep_the_strictest_body_limit() {
    for handler_mode in [false, true] {
        for limits in [[16, 128, 128], [128, 16, 128], [128, 128, 16]] {
            let (probe, entered, cleaned) = Probe::new();
            let fixture = Fixture::spawn(nested_application(&probe, limits), handler_mode);
            let response = fixture.request(
                "/api/v2/echo/7?token=a%2Fb",
                Some((
                    br#""this body exceeds every sixteen-byte policy""#,
                    &entered,
                )),
            );
            assert_eq!(response.status, 413, "limits {limits:?}");
            cleaned
                .recv_timeout(CLIENT_TIMEOUT)
                .expect("oversized upload cleanup");
            let events = probe.events();
            assert!(events.contains(&"child before".to_owned()));
            assert!(
                !events
                    .iter()
                    .any(|event| event == "body" || event == "background")
            );
            for label in ["child", "middle", "parent"] {
                let name = format!("{label} request cleanup");
                assert_eq!(events.iter().filter(|event| **event == name).count(), 1);
            }
        }
    }
}

struct PendingUpgrade {
    probe: Probe,
    admitted: mpsc::Sender<()>,
}

impl Middleware for PendingUpgrade {
    fn before<'a>(
        &'a self,
        _context: &'a RequestContext,
        request: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        let background = self.probe.clone();
        request
            .background_tasks()
            .add(move || background.record("background"));
        Box::pin(std::future::ready(ControlFlow::Continue))
    }

    fn after<'a>(
        &'a self,
        _context: &'a RequestContext,
        _request: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        self.probe.record("handshake admitted");
        self.admitted.send(()).unwrap();
        Box::pin(HeldUpgrade {
            response,
            probe: self.probe.clone(),
        })
    }
}

struct HeldUpgrade {
    response: Response,
    probe: Probe,
}

impl Future for HeldUpgrade {
    type Output = Response;

    fn poll(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<Response> {
        Poll::Pending
    }
}

impl Drop for HeldUpgrade {
    fn drop(&mut self) {
        assert_eq!(self.response.status(), StatusCode::SWITCHING_PROTOCOLS);
        self.probe.record("handshake future dropped");
    }
}

fn websocket_timeout_application(
    probe: &Probe,
    admitted: mpsc::Sender<()>,
    sessions: Arc<AtomicUsize>,
    parent_ms: u64,
    child_ms: u64,
) -> App {
    let child = App::builder()
        .config(
            AppConfig::new()
                .request_timeout_ms(child_ms)
                .max_body_size(128),
        )
        .state("child".to_owned())
        .middleware(ObserveScope {
            label: "child",
            path: "/socket",
            root: "/gateway/api",
            limit: 128,
            probe: probe.clone(),
        })
        .middleware(PendingUpgrade {
            probe: probe.clone(),
            admitted,
        })
        .websocket(
            "/socket",
            move |_: &RequestContext, _: &mut Request, _: WebSocket| {
                sessions.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(()))
            },
        )
        .build();
    App::builder()
        .config(
            AppConfig::new()
                .root_path("/gateway")
                .request_timeout_ms(parent_ms)
                .max_body_size(128),
        )
        .state("parent".to_owned())
        .middleware(ObserveScope {
            label: "parent",
            path: "/api/socket",
            root: "/gateway",
            limit: 128,
            probe: probe.clone(),
        })
        .mount("/api", child)
        .build()
}

#[test]
fn websocket_admission_timeouts_withhold_upgrade_and_discard_success_work() {
    // These are the two real WebSocket transport owners. The generic Handler
    // transport intentionally dispatches HTTP only and cannot accept an upgrade.
    for mode in [ServeMode::App, ServeMode::ConcurrentApp] {
        for (parent_ms, child_ms) in [(3_000, 250), (250, 3_000)] {
            let (probe, _entered, cleaned) = Probe::new();
            let (admitted_tx, admitted) = mpsc::channel();
            let sessions = Arc::new(AtomicUsize::new(0));
            let app = websocket_timeout_application(
                &probe,
                admitted_tx,
                Arc::clone(&sessions),
                parent_ms,
                child_ms,
            );
            let fixture = Fixture::spawn_mode(app, mode);
            let started = Instant::now();
            let response = fixture.websocket_request("/api/socket", &admitted);
            assert_eq!(response.status, 504);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "shorter handshake timeout was ignored"
            );
            assert!(!response.headers.contains_key("upgrade"));
            assert!(!response.headers.contains_key("sec-websocket-accept"));
            cleaned
                .recv_timeout(CLIENT_TIMEOUT)
                .expect("abandoned handshake cleanup");
            drop(fixture);
            assert_eq!(sessions.load(Ordering::SeqCst), 0);
            let events = probe.events();
            assert!(!events.iter().any(|event| event == "background"));
            let index = |name: &str| events.iter().position(|event| event == name).unwrap();
            assert!(index("handshake admitted") < index("handshake future dropped"));
            assert!(index("handshake future dropped") < index("child function cleanup"));
            let deadlines = probe.deadlines.lock().unwrap();
            if child_ms < parent_ms {
                assert!(deadlines["child"] + Duration::from_secs(1) < deadlines["parent"]);
                assert_eq!(
                    response
                        .headers
                        .get("x-restored-parent")
                        .map(String::as_str),
                    Some("yes")
                );
                assert!(index("handshake future dropped") < index("parent after"));
                assert!(index("parent after") < index("child function cleanup"));
            } else {
                assert_eq!(deadlines["child"], deadlines["parent"]);
                assert!(!response.headers.contains_key("x-restored-parent"));
                assert!(!events.iter().any(|event| event == "parent after"));
            }
            assert!(index("child function cleanup") < index("parent function cleanup"));
            assert!(index("parent function cleanup") < index("child request cleanup"));
            assert!(index("child request cleanup") < index("parent request cleanup"));
            for label in ["child", "parent"] {
                for scope in ["function", "request"] {
                    let name = format!("{label} {scope} cleanup");
                    assert_eq!(events.iter().filter(|event| **event == name).count(), 1);
                }
            }
        }
    }
}
