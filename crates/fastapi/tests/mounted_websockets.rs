//! Mounted WebSocket admission, session ownership, and cancellation finalization.

#![allow(clippy::unused_async)]

use fastapi_rust::core::middleware::{BoxFuture, ControlFlow, Middleware};
use fastapi_rust::extract::{AppState, PathParams};
use fastapi_rust::prelude::*;
use std::future::Future;
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

fn ready<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("this fixture uses immediately ready admission and cleanup"),
    }
}

/// Exercise the real WebSocket type without a mock transport or extra runtime
/// dependency. TryFrom delegates to asupersync's std-stream constructor.
fn socket_pair() -> (WebSocket, TcpStream) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (server, _) = listener.accept().unwrap();
    (
        WebSocket::new(server.try_into().unwrap(), Vec::new()),
        client,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct View {
    phase: &'static str,
    app: &'static str,
    path: String,
    root: String,
    room: Option<String>,
    request_id: u64,
    has_deadline: bool,
}

#[derive(Default)]
struct Trace {
    events: Mutex<Vec<String>>,
    views: Mutex<Vec<View>>,
}

impl Trace {
    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    fn count(&self, event: &str) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|value| value.as_str() == event)
            .count()
    }

    fn clear(&self) {
        self.events.lock().unwrap().clear();
        self.views.lock().unwrap().clear();
    }
}

#[derive(Clone)]
struct ScopeState {
    name: &'static str,
    trace: Arc<Trace>,
}

impl ScopeState {
    fn record(&self, event: &str) {
        self.trace
            .events
            .lock()
            .unwrap()
            .push(format!("{} {event}", self.name));
    }
}

fn state(req: &Request) -> ScopeState {
    req.get_extension::<AppState>()
        .unwrap()
        .get::<ScopeState>()
        .unwrap()
        .clone()
}

fn staged_status(app: &str) -> StatusCode {
    match app {
        "parent" => StatusCode::CREATED,
        "middle" => StatusCode::ACCEPTED,
        "child" => StatusCode::PARTIAL_CONTENT,
        _ => panic!("unknown fixture application"),
    }
}

fn record_view(ctx: &RequestContext, req: &Request, phase: &'static str) {
    let state = state(req);
    state.trace.views.lock().unwrap().push(View {
        phase,
        app: state.name,
        path: req.path().to_string(),
        root: req.root_path().to_string(),
        room: req
            .get_extension::<PathParams>()
            .and_then(|params| params.get("room"))
            .map(str::to_owned),
        request_id: ctx.request_id(),
        has_deadline: ctx.deadline().is_some(),
    });
}

#[derive(Clone)]
struct Provider(&'static str);

impl FromDependency for Provider {
    type Error = HttpError;

    async fn from_dependency(
        _ctx: &RequestContext,
        _req: &mut Request,
    ) -> Result<Self, Self::Error> {
        Ok(Self("unconfigured"))
    }
}

#[derive(Clone)]
struct Managed<const FUNCTION: bool> {
    token: Arc<()>,
}

impl<const FUNCTION: bool> FromDependencyWithCleanup for Managed<FUNCTION> {
    type Value = Self;
    type Error = HttpError;

    async fn setup(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<(Self, Option<CleanupFn>), Self::Error> {
        let State(state) = State::<ScopeState>::from_request(ctx, req).await.unwrap();
        state.record(if FUNCTION {
            "setup function"
        } else {
            "setup request"
        });
        let cleanup: CleanupFn = Box::new(move || {
            Box::pin(async move {
                state.record(if FUNCTION {
                    "cleanup function"
                } else {
                    "cleanup request"
                });
            })
        });
        Ok((
            Self {
                token: Arc::new(()),
            },
            Some(cleanup),
        ))
    }
}

struct Observe;

impl Middleware for Observe {
    fn before<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        Box::pin(async move {
            assert_eq!(ctx.response().status(), None);
            ctx.response().set_status(staged_status(state(req).name));
            let provider = Depends::<Provider>::from_request(ctx, req).await.unwrap();
            assert_eq!(provider.0.0, state(req).name);
            DependsCleanup::<Managed<true>, FunctionScope>::from_request(ctx, req)
                .await
                .unwrap();
            DependsCleanup::<Managed<false>>::from_request(ctx, req)
                .await
                .unwrap();
            record_view(ctx, req, "before");
            ControlFlow::Continue
        })
    }

    fn after<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        let state = state(req);
        assert_eq!(ctx.response().status(), Some(staged_status(state.name)));
        assert!(
            !state
                .trace
                .events()
                .iter()
                .any(|event| event.ends_with("cleanup function")),
            "handshake function resources must outlive all after hooks"
        );
        record_view(ctx, req, "after");
        Box::pin(std::future::ready(response))
    }
}

struct AdmissionLease(Arc<()>);

fn child(trace: &Arc<Trace>, pending: bool) -> Arc<App> {
    let app = Arc::new(
        App::builder()
            .config(
                AppConfig::new()
                    .root_path("/standalone-child")
                    .request_timeout_ms(1_000),
            )
            .state(ScopeState {
                name: "child",
                trace: Arc::clone(trace),
            })
            .middleware(Observe)
            .dependency(RouterDependency::new_boxed(
                "remember admission cache",
                |ctx, req| {
                    Box::pin(async move {
                        let lease = DependsCleanup::<Managed<false>>::from_request(ctx, req)
                            .await
                            .unwrap();
                        req.insert_extension(AdmissionLease(Arc::clone(&lease.0.token)));
                        Ok(())
                    })
                },
            ))
            .websocket("/rooms/{room}", move |ctx, req, ws| {
                let state = state(req);
                assert_eq!(state.name, "child");
                assert_eq!(ctx.response().status(), Some(StatusCode::PARTIAL_CONTENT));
                ctx.response().set_status(StatusCode::NO_CONTENT);
                assert!(
                    ctx.deadline().is_none(),
                    "the HTTP deadline must end at upgrade"
                );
                let provider = ready(Depends::<Provider>::from_request(ctx, req)).unwrap();
                assert_eq!(provider.0.0, "child");
                let lease =
                    ready(DependsCleanup::<Managed<false>>::from_request(ctx, req)).unwrap();
                assert!(Arc::ptr_eq(
                    &lease.0.token,
                    &req.get_extension::<AdmissionLease>().unwrap().0
                ));
                ready(DependsCleanup::<Managed<true>, FunctionScope>::from_request(ctx, req))
                    .unwrap();
                let Path(room) = ready(Path::<String>::from_request(ctx, req)).unwrap();
                assert_eq!(room, "42");
                assert_eq!(req.query(), Some("mode=live"));
                assert!(req.raw_target().unwrap().ends_with("/rooms/42?mode=live"));
                record_view(ctx, req, "session");
                state.record("session");
                req.background_tasks().add(move || {
                    assert_eq!(state.trace.count("child cleanup function"), 2);
                    assert_eq!(state.trace.count("child cleanup request"), 0);
                    state.record("background");
                });
                async move {
                    let _socket = ws;
                    if pending {
                        std::future::pending::<()>().await;
                    }
                    Ok(())
                }
            })
            .build(),
    );
    app.override_dependency_value(Provider("child"));
    app
}

fn context(app: &App, id: u64) -> RequestContext {
    let cx = Cx::for_testing();
    // Only exercise deadline propagation here. Live transport tests cover
    // deadline enforcement with an authorized runtime timer.
    let deadline = cx.now() + Duration::from_secs(1);
    RequestContext::with_overrides(cx, id, app.dependency_overrides()).with_deadline(deadline)
}

fn request(path: &str) -> Request {
    let mut req = Request::new(Method::Get, path);
    req.set_query(Some("mode=live".to_string()));
    req.set_raw_target(format!("{path}?mode=live"));
    req
}

fn assert_parent_view(ctx: &RequestContext, req: &Request, path: &str) {
    assert_eq!(state(req).name, "parent");
    assert_eq!(req.path(), path);
    assert_eq!(req.root_path(), "/proxy");
    assert!(
        req.get_extension::<PathParams>()
            .is_none_or(|params| params.0.is_empty())
    );
    assert_eq!(req.query(), Some("mode=live"));
    assert_eq!(req.raw_target(), Some(format!("{path}?mode=live").as_str()));
    assert!(ctx.deadline().is_some());
    assert_eq!(ctx.response().status(), Some(StatusCode::CREATED));
}

fn finalize(ctx: &RequestContext, req: &mut Request, trace: &Trace) {
    ready(App::take_background_tasks(req).unwrap().execute_all());
    ready(ctx.run_request_cleanups());
    let events = trace.events();
    let background = events
        .iter()
        .position(|event| event == "child background")
        .unwrap();
    let request_cleanup = events
        .iter()
        .position(|event| event == "child cleanup request")
        .unwrap();
    assert!(background < request_cleanup);
    assert_eq!(trace.count("child setup request"), 1);
    assert_eq!(trace.count("child cleanup request"), 1);
    assert_eq!(trace.count("child setup function"), 2);
    assert_eq!(trace.count("child cleanup function"), 2);
    assert_eq!(trace.count("parent cleanup function"), 1);
    assert_eq!(trace.count("parent cleanup request"), 1);
    assert_eq!(ready(ctx.run_request_cleanups()), 0);
    assert_eq!(trace.events(), events);
}

#[test]
fn shared_mounted_websocket_sessions_preserve_child_services_and_admission_cache() {
    let trace = Arc::new(Trace::default());
    let child = child(&trace, false);
    let app = App::builder()
        .config(AppConfig::new().root_path("/proxy"))
        .state(ScopeState {
            name: "parent",
            trace: Arc::clone(&trace),
        })
        .middleware(Observe)
        .mount("/left", Arc::clone(&child))
        .mount("/right", child)
        .build();
    app.override_dependency_value(Provider("parent"));
    assert_eq!(app.websocket_route_count(), 2);
    for prefix in ["/left", "/right"] {
        trace.clear();
        let path = format!("{prefix}/rooms/42");
        let ctx = context(&app, 17);
        let mut req = request(&path);
        assert!(app.has_websocket_route(&path));
        assert_eq!(
            ready(app.handle_websocket_upgrade(&ctx, &mut req, "test-accept")).status(),
            StatusCode::SWITCHING_PROTOCOLS
        );
        assert_parent_view(&ctx, &req, &path);
        // Mirror the transport's function-scope drain after the 101 handshake.
        ready(ctx.run_function_cleanups());
        assert_eq!(trace.count("child cleanup function"), 1);
        assert_eq!(trace.count("child cleanup request"), 0);
        let (ws, mut peer) = socket_pair();
        ready(app.handle_websocket(&ctx, &mut req, ws)).unwrap();
        assert_eq!(peer.read(&mut [0u8; 1]).unwrap(), 0);
        assert_parent_view(&ctx, &req, &path);
        let views = trace.views.lock().unwrap().clone();
        assert_eq!(
            views
                .iter()
                .map(|view| (view.app, view.phase))
                .collect::<Vec<_>>(),
            [
                ("parent", "before"),
                ("child", "before"),
                ("child", "after"),
                ("parent", "after"),
                ("child", "session")
            ]
        );
        let session = views.last().unwrap();
        assert_eq!(session.path, "/rooms/42");
        assert_eq!(session.root, format!("/proxy{prefix}"));
        assert_eq!(session.room.as_deref(), Some("42"));
        assert_eq!(session.request_id, 17);
        assert!(!session.has_deadline);
        assert!(views[..4].iter().all(|view| view.has_deadline));
        finalize(&ctx, &mut req, &trace);
    }
    assert!(!app.has_websocket_route("/leftover/rooms/42"));
}

#[test]
fn dropping_a_mounted_session_restores_outer_metadata_and_drains_child_before_background() {
    let trace = Arc::new(Trace::default());
    let app = App::builder()
        .config(AppConfig::new().root_path("/proxy"))
        .state(ScopeState {
            name: "parent",
            trace: Arc::clone(&trace),
        })
        .middleware(Observe)
        .mount("/child", child(&trace, true))
        .build();
    app.override_dependency_value(Provider("parent"));
    let ctx = context(&app, 29);
    let path = "/child/rooms/42";
    let mut req = request(path);
    assert_eq!(
        ready(app.handle_websocket_upgrade(&ctx, &mut req, "test-accept")).status(),
        StatusCode::SWITCHING_PROTOCOLS
    );
    ready(ctx.run_function_cleanups());
    let (ws, mut peer) = socket_pair();
    let mut session = Box::pin(app.handle_websocket(&ctx, &mut req, ws));
    assert!(
        session
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(trace.count("child setup function"), 2);
    assert_eq!(trace.count("child cleanup function"), 1);
    drop(session);
    assert_eq!(peer.read(&mut [0u8; 1]).unwrap(), 0);
    assert_parent_view(&ctx, &req, path);
    // Cancellation bypasses the tail of handle_websocket. The outer owner must
    // still reach the re-armed child function cleanup before background work.
    ready(ctx.run_function_cleanups());
    assert_eq!(trace.count("child cleanup function"), 2);
    assert_eq!(trace.count("child cleanup request"), 0);
    finalize(&ctx, &mut req, &trace);
}

#[test]
fn nested_websocket_mounts_keep_the_deepest_admitted_scope_and_route_discovery() {
    let trace = Arc::new(Trace::default());
    let child = child(&trace, false);
    let middle = Arc::new(
        App::builder()
            .config(AppConfig::new().root_path("/standalone-middle"))
            .state(ScopeState {
                name: "middle",
                trace: Arc::clone(&trace),
            })
            .middleware(Observe)
            .mount("/inner", Arc::clone(&child))
            .build(),
    );
    middle.override_dependency_value(Provider("middle"));
    let app = App::builder()
        .config(AppConfig::new().root_path("/proxy"))
        .state(ScopeState {
            name: "parent",
            trace: Arc::clone(&trace),
        })
        .middleware(Observe)
        .mount("/outer", middle)
        .mount("/alias", child)
        .websocket("/own", |_, _, _| async { Ok(()) })
        .build();
    app.override_dependency_value(Provider("parent"));
    assert_eq!(app.websocket_route_count(), 3);
    for path in ["/outer/inner/rooms/42", "/alias/rooms/42", "/own"] {
        assert!(app.has_websocket_route(path), "{path}");
    }
    for path in [
        "/outer/rooms/42",
        "/outer/innerish/rooms/42",
        "/outermost/inner/rooms/42",
        "/missing",
    ] {
        assert!(!app.has_websocket_route(path), "{path}");
    }
    let ctx = context(&app, 31);
    let path = "/outer/inner/rooms/42";
    let mut req = request(path);
    assert_eq!(
        ready(app.handle_websocket_upgrade(&ctx, &mut req, "test-accept")).status(),
        StatusCode::SWITCHING_PROTOCOLS
    );
    ready(ctx.run_function_cleanups());
    let (ws, _peer) = socket_pair();
    ready(app.handle_websocket(&ctx, &mut req, ws)).unwrap();
    assert_parent_view(&ctx, &req, path);
    let views = trace.views.lock().unwrap().clone();
    let session = views.last().unwrap();
    assert_eq!(session.app, "child");
    assert_eq!(session.path, "/rooms/42");
    assert_eq!(session.root, "/proxy/outer/inner");
    assert_eq!(session.room.as_deref(), Some("42"));
    let middle_after = views
        .iter()
        .find(|view| view.app == "middle" && view.phase == "after")
        .unwrap();
    assert_eq!(middle_after.path, "/inner/rooms/42");
    assert_eq!(middle_after.root, "/proxy/outer");
    assert!(middle_after.room.is_none());
    finalize(&ctx, &mut req, &trace);
    assert_eq!(trace.count("middle cleanup function"), 1);
    assert_eq!(trace.count("middle cleanup request"), 1);
}

#[test]
fn mounted_rejections_and_forged_upgrades_never_admit_a_websocket_session() {
    for (guard_status, expected) in [
        (StatusCode::FORBIDDEN, StatusCode::FORBIDDEN),
        (
            StatusCode::SWITCHING_PROTOCOLS,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let trace = Arc::new(Trace::default());
        let sessions = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::clone(&sessions);
        let child = App::builder()
            .state(ScopeState {
                name: "child",
                trace: Arc::clone(&trace),
            })
            .middleware(Observe)
            .dependency(RouterDependency::new(
                "reject mounted upgrade",
                move |_, _| std::future::ready(Err(Response::with_status(guard_status))),
            ))
            .websocket("/ws", move |_, _, _| {
                recorded.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(()))
            })
            .build();
        child.override_dependency_value(Provider("child"));
        let app = App::builder()
            .config(AppConfig::new().root_path("/proxy"))
            .state(ScopeState {
                name: "parent",
                trace: Arc::clone(&trace),
            })
            .middleware(Observe)
            .mount("/child", child)
            .build();
        app.override_dependency_value(Provider("parent"));
        let ctx = context(&app, 41);
        let mut req = request("/child/ws");
        assert_eq!(
            ready(app.handle_websocket_upgrade(&ctx, &mut req, "test-accept")).status(),
            expected
        );
        assert_parent_view(&ctx, &req, "/child/ws");
        let (ws, _peer) = socket_pair();
        assert!(matches!(
            ready(app.handle_websocket(&ctx, &mut req, ws)),
            Err(WebSocketError::Protocol(
                "websocket handshake was not admitted"
            ))
        ));
        assert_eq!(sessions.load(Ordering::SeqCst), 0);
        assert!(App::take_background_tasks(&mut req).is_none());
        ready(ctx.run_request_cleanups());
        assert_eq!(trace.count("child cleanup function"), 1);
        assert_eq!(trace.count("child cleanup request"), 1);
    }
}

#[test]
fn bare_mounts_and_raw_parent_misses_admit_child_websocket_routes() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let child_calls = Arc::clone(&calls);
    let canonical_calls = Arc::clone(&calls);
    let child = App::builder()
        .websocket("/", move |_, request, _| {
            child_calls.lock().unwrap().push((
                "child",
                request.path().to_owned(),
                request.root_path().to_owned(),
            ));
            std::future::ready(Ok(()))
        })
        .websocket("/canonical", move |_, request, _| {
            canonical_calls.lock().unwrap().push((
                "child",
                request.path().to_owned(),
                request.root_path().to_owned(),
            ));
            std::future::ready(Ok(()))
        })
        .build();
    let parent_calls = Arc::clone(&calls);
    let app =
        App::builder()
            .config(AppConfig::new().root_path("/proxy").trailing_slash_mode(
                fastapi_rust::core::routing::TrailingSlashMode::RedirectWithSlash,
            ))
            .websocket("/api/canonical/", move |_, request, _| {
                parent_calls.lock().unwrap().push((
                    "parent",
                    request.path().to_owned(),
                    request.root_path().to_owned(),
                ));
                std::future::ready(Ok(()))
            })
            .mount("/api", child)
            .build();
    for path in ["/api", "/api/", "/api/canonical", "/api/canonical/"] {
        assert!(app.has_websocket_route(path), "{path}");
        let ctx = context(&app, 51);
        let mut req = request(path);
        let response = ready(app.handle_websocket_upgrade(&ctx, &mut req, "test-accept"));
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS, "{path}");
        assert!(
            response
                .headers()
                .iter()
                .all(|(name, _)| name != "location")
        );
        ready(ctx.run_function_cleanups());
        let (ws, _peer) = socket_pair();
        ready(app.handle_websocket(&ctx, &mut req, ws)).unwrap();
        assert_eq!(req.path(), path);
        assert_eq!(req.root_path(), "/proxy");
        ready(ctx.run_request_cleanups());
    }
    assert_eq!(
        *calls.lock().unwrap(),
        [
            ("child", "/".to_owned(), "/proxy/api".to_owned()),
            ("child", "/".to_owned(), "/proxy/api".to_owned()),
            ("child", "/canonical".to_owned(), "/proxy/api".to_owned()),
            ("parent", "/api/canonical/".to_owned(), "/proxy".to_owned()),
        ]
    );
}

#[test]
fn mounted_router_negotiates_required_protocol_before_opening_a_session() {
    let route = WebSocketRouteEntry::new("/events", |_, _, ws| async move {
        assert_eq!(ws.subprotocol(), Some("events.v2"));
        Ok(())
    })
    .require_subprotocols(["events.v2", "events.v1"]);
    let child = App::builder()
        .include_router(APIRouter::new().websocket_route_entry(route))
        .build();
    let app = App::builder().mount("/api", child).build();
    let ctx = context(&app, 1);
    let mut req = request("/api/events");
    req.headers_mut().append("Sec-WebSocket-Protocol", b"events.v1, other".to_vec());
    req.headers_mut().append("sec-websocket-protocol", b"events.v2".to_vec());
    let response = ready(app.handle_websocket_upgrade(&ctx, &mut req, "accept"));
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    let selected: Vec<_> = response.headers().iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-protocol"))
        .map(|(_, value)| value.as_slice())
        .collect();
    assert_eq!(selected, vec![b"events.v2".as_slice()]);
    let (ws, _client) = socket_pair();
    ready(app.handle_websocket(&ctx, &mut req, ws)).unwrap();

    for offers in [None, Some("EVENTS.V2"), Some("events.v1, events.v1"), Some("events.v1, bad token")] {
        let mut req = request("/api/events");
        if let Some(offers) = offers {
            req.headers_mut().append("sec-websocket-protocol", offers.as_bytes().to_vec());
        }
        let response = ready(app.handle_websocket_upgrade(&ctx, &mut req, "accept"));
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let (ws, _client) = socket_pair();
        assert!(ready(app.handle_websocket(&ctx, &mut req, ws)).is_err());
    }
}

#[test]
fn middleware_cannot_upgrade_with_an_unoffered_subprotocol() {
    struct ChangeProtocol;
    impl Middleware for ChangeProtocol {
        fn before<'a>(&'a self, _: &'a RequestContext, req: &'a mut Request) -> BoxFuture<'a, ControlFlow> {
            req.headers_mut().insert("sec-websocket-protocol", b"other".to_vec());
            Box::pin(std::future::ready(ControlFlow::Continue))
        }

        fn after<'a>(&'a self, _: &'a RequestContext, _: &'a Request, response: Response) -> BoxFuture<'a, Response> {
            Box::pin(std::future::ready(response.header("sec-websocket-protocol", b"other".to_vec())))
        }
    }
    let app = App::builder()
        .middleware(ChangeProtocol)
        .websocket("/ws", |_, _, _| async { Ok(()) })
        .build();
    let mut req = request("/ws");
    req.headers_mut().append("sec-websocket-protocol", b"original".to_vec());
    let ctx = context(&app, 2);
    let response = ready(app.handle_websocket_upgrade(&ctx, &mut req, "accept"));
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let (ws, _client) = socket_pair();
    assert!(ready(app.handle_websocket(&ctx, &mut req, ws)).is_err());
}

#[test]
fn named_websocket_urls_round_trip_across_router_and_mount_prefixes() {
    let route = WebSocketRouteEntry::new("/rooms/{id:int}/", |_, _, _| async { Ok(()) })
        .name("room");
    let child = Arc::new(
        App::builder()
            .include_router(APIRouter::with_prefix("/live").websocket_route_entry(route))
            .build(),
    );
    let app = App::builder()
        .config(AppConfig::new().root_path("/proxy"))
        .mount_named("/v1", "stable", Arc::clone(&child))
        .mount_named("/preview", "preview", child)
        .build();
    for (name, prefix) in [("stable:room", "/v1"), ("preview:room", "/preview")] {
        let url = app.url_for(name, &[("id", "42")], &[("topic", "a/b")]).unwrap();
        assert_eq!(url, format!("/proxy{prefix}/live/rooms/42/?topic=a%2Fb"));
        let mut req = Request::from_target(Method::Get, url.strip_prefix("/proxy").unwrap()).unwrap();
        assert!(app.has_websocket_route(req.path()));
        let ctx = context(&app, 1);
        let response = ready(app.handle_websocket_upgrade(&ctx, &mut req, "accept"));
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        let (ws, _client) = socket_pair();
        ready(app.handle_websocket(&ctx, &mut req, ws)).unwrap();
        assert!(app.url_for(name, &[("id", "not-an-int")], &[]).is_err());
    }
}
