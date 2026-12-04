//! Independent mounted apps through the public facade and real request pipeline.

#![allow(clippy::unused_async, clippy::result_large_err)]

use fastapi_rust::core::docs::DocsConfig;
use fastapi_rust::core::routing::TrailingSlashMode;
use fastapi_rust::core::{AppState, BoxFuture, ControlFlow, Middleware};
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{OpenApiConfig, ResponseBody};
use serde_json::{Value, json};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

fn ready<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("this fixture uses immediately ready work"),
    }
}

type Events = Arc<Mutex<Vec<String>>>;

fn record(events: &Events, event: impl Into<String>) {
    events.lock().unwrap().push(event.into());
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

struct Observe {
    label: &'static str,
    events: Events,
}

impl Middleware for Observe {
    fn before<'a>(
        &'a self,
        context: &'a RequestContext,
        request: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        Box::pin(async move {
            assert_eq!(context.response().status(), None);
            if self.label == "parent" {
                context.response().set_status(StatusCode::CREATED);
                context
                    .response()
                    .set_header("x-parent-staged", b"parent only".to_vec());
            }
            let provider = Depends::<Provider>::from_request(context, request)
                .await
                .unwrap();
            let State(state) = State::<String>::from_request(context, request)
                .await
                .unwrap();
            record(
                &self.events,
                format!(
                    "{} before {} {} {state} {}",
                    self.label,
                    request.path(),
                    request.root_path(),
                    provider.0.0,
                ),
            );
            ControlFlow::Continue
        })
    }

    fn after<'a>(
        &'a self,
        context: &'a RequestContext,
        request: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        if self.label == "parent" {
            // Child value conversion must not consume the parent's staged
            // metadata or inherit its status and headers.
            assert_eq!(context.response().status(), Some(StatusCode::CREATED));
        }
        let state = request
            .get_extension::<AppState>()
            .unwrap()
            .get::<String>()
            .unwrap();
        record(
            &self.events,
            format!(
                "{} after {} {} {state}",
                self.label,
                request.path(),
                request.root_path()
            ),
        );
        Box::pin(std::future::ready(response))
    }
}

#[get("/items/{id}", operation_id = "mounted_item")]
async fn item(
    Path(id): Path<u32>,
    State(state): State<String>,
    provider: Depends<Provider>,
    response: ResponseContext,
    request: &Request,
) -> Json<Value> {
    response.set_header("x-child", b"yes".to_vec());
    Json(json!({
        "id": id, "state": state, "provider": provider.0.0,
        "path": request.path(), "root": request.root_path(),
        "raw": request.raw_target(), "query": request.query(),
        "url": request.url_for("mounted_item", &[("id", "42")], &[("q", "a/b")]).unwrap(),
    }))
}

#[get("/failure")]
async fn failure() -> Result<(), HttpError> {
    Err(HttpError::forbidden())
}

fn text(_: &RequestContext, _: &mut Request) -> std::future::Ready<Response> {
    std::future::ready(Response::ok().body_text("parent"))
}

#[test]
fn mounted_apps_isolate_state_providers_guards_and_errors_and_restore_parent_middleware() {
    let events = Events::default();
    let guard_events = Arc::clone(&events);
    let child = App::builder()
        .state("child state".to_owned())
        .middleware(Observe {
            label: "child",
            events: Arc::clone(&events),
        })
        .dependency(RouterDependency::new("child policy", move |_, _| {
            record(&guard_events, "child guard");
            std::future::ready(Ok(()))
        }))
        .exception_handler::<HttpError, _>(|_, _| {
            Response::with_status(StatusCode::UNAUTHORIZED).body_text("child error")
        })
        .route_entry(item_route())
        .route_entry(failure_route())
        .build();
    child.override_dependency_value(Provider("child provider".to_owned()));
    let parent = App::builder()
        .config(AppConfig::new().root_path("/proxy"))
        .state("parent state".to_owned())
        .middleware(Observe {
            label: "parent",
            events: Arc::clone(&events),
        })
        .dependency(RouterDependency::new("parent policy", |_, _| {
            std::future::ready(Err(Response::with_status(StatusCode::FORBIDDEN)))
        }))
        .exception_handler::<HttpError, _>(|_, _| Response::ok().body_text("parent error"))
        .get("/own", text)
        .mount("/api", child)
        .build();
    parent.override_dependency_value(Provider("parent provider".to_owned()));
    let client = TestClient::new(parent);
    let response = client.get("/api/items/7?q=a%2Fb").send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.header_str("x-child"), Some("yes"));
    assert_eq!(response.header_str("x-parent-staged"), None);
    assert_eq!(
        response.json::<Value>().unwrap(),
        json!({
            "id": 7, "state": "child state", "provider": "child provider",
            "path": "/items/7", "root": "/proxy/api", "raw": "/api/items/7?q=a%2Fb",
            "query": "q=a%2Fb", "url": "/proxy/api/items/42?q=a%2Fb",
        })
    );
    assert_eq!(
        *events.lock().unwrap(),
        [
            "parent before /api/items/7 /proxy parent state parent provider",
            "child before /items/7 /proxy/api child state child provider",
            "child guard",
            "child after /items/7 /proxy/api child state",
            "parent after /api/items/7 /proxy parent state",
        ]
    );
    assert_eq!(client.get("/own").send().status(), StatusCode::FORBIDDEN);
    let failure = client.get("/api/failure").send();
    assert_eq!(failure.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(failure.text(), "child error");
}

#[get("/", operation_id = "mounted_root")]
async fn child_root(request: &Request) -> Json<Value> {
    Json(
        json!({"root": request.root_path(), "url": request.url_for("mounted_root", &[], &[]).unwrap()}),
    )
}

fn documented_child(include_root: bool) -> Arc<App> {
    Arc::new(
        App::builder()
            .config(
                AppConfig::new()
                    .root_path("/standalone")
                    .root_path_in_servers(include_root),
            )
            .openapi(
                OpenApiConfig::new()
                    .title("Child API")
                    .server("https://api.example.com", None),
            )
            .enable_docs(DocsConfig::default())
            .route_entry(child_root_route())
            .build(),
    )
}

#[test]
fn shared_and_nested_mounts_serve_independent_docs_and_public_urls() {
    let child = documented_child(true);
    let original = child.openapi_spec().unwrap().to_owned();
    let nested = App::builder().mount("/deep", Arc::clone(&child)).build();
    let client = TestClient::new(
        App::builder()
            .config(AppConfig::new().root_path("/proxy"))
            .openapi(OpenApiConfig::new().title("Parent API"))
            .get("/own", text)
            .mount("/first", Arc::clone(&child))
            .mount("/second", nested)
            .build(),
    );

    for (local, root) in [
        ("/first", "/proxy/first"),
        ("/second/deep", "/proxy/second/deep"),
        ("/first", "/proxy/first"),
    ] {
        let response = client.get(&format!("{local}/")).send();
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({"root": root, "url": format!("{root}/")})
        );
        let spec: Value = client
            .get(&format!("{local}/openapi.json"))
            .send()
            .json()
            .unwrap();
        assert_eq!(spec["info"]["title"], "Child API");
        assert_eq!(
            spec["servers"],
            json!([{"url": root}, {"url": "https://api.example.com"}])
        );
        assert_eq!(
            spec["paths"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["/"]
        );
        let docs = client.get(&format!("{local}/docs")).send();
        assert!(docs.text().contains(&format!("{root}/openapi.json")));
        assert!(
            docs.text()
                .contains(&format!("{root}/docs/oauth2-redirect"))
        );
        assert!(!docs.text().contains("/standalone/"));
        assert!(
            client
                .get(&format!("{local}/redoc"))
                .send()
                .text()
                .contains(&format!("{root}/openapi.json"))
        );
        assert_eq!(
            client
                .get(&format!("{local}/docs/oauth2-redirect"))
                .send()
                .status(),
            StatusCode::OK
        );
    }
    assert_eq!(child.openapi_spec().unwrap(), original);
    let standalone: Value = serde_json::from_str(&original).unwrap();
    assert_eq!(standalone["servers"][0]["url"], "/standalone");
    let parent: Value = client.get("/openapi.json").send().json().unwrap();
    assert_eq!(parent["info"]["title"], "Parent API");
    assert_eq!(
        parent["paths"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["/own"]
    );

    let client = TestClient::new(
        App::builder()
            .mount("/no-root", documented_child(false))
            .build(),
    );
    let spec: Value = client.get("/no-root/openapi.json").send().json().unwrap();
    assert_eq!(spec["servers"], json!([{"url": "https://api.example.com"}]));
}

#[test]
fn longest_segment_prefix_and_parent_method_routing_take_precedence() {
    let client = TestClient::new(
        App::builder()
            .config(
                AppConfig::new()
                    .root_path("/proxy")
                    .trailing_slash_mode(TrailingSlashMode::RedirectWithSlash),
            )
            .get("/api/local", text)
            .get("/api/canonical/", text)
            .mount(
                "/",
                App::builder()
                    .get("/fallback", |_, _| std::future::ready("fallback"))
                    .build(),
            )
            .mount(
                "/api",
                App::builder()
                    .config(
                        AppConfig::new().trailing_slash_mode(TrailingSlashMode::RedirectWithSlash),
                    )
                    .get("/", |_, _| std::future::ready("api"))
                    .get("/items", |_, _| std::future::ready("items"))
                    .get("/canonical", |_, _| std::future::ready("child canonical"))
                    .get("/slash/", |_, _| std::future::ready("child slash"))
                    .post("/local", |_, _| std::future::ready("child post"))
                    .get("/v2/missing", |_, _| std::future::ready("wrong mount"))
                    .build(),
            )
            .mount(
                "/api/v2/",
                App::builder()
                    .get("/items", |_, _| std::future::ready("v2"))
                    .build(),
            )
            .build(),
    );
    assert_eq!(client.get("/api/items").send().text(), "items");
    assert_eq!(client.get("/api/v2/items").send().text(), "v2");
    assert_eq!(
        client.get("/api/v2/missing").send().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client.get("/apiary/items").send().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(client.get("/fallback").send().text(), "fallback");
    assert_eq!(client.get("/api/local").send().text(), "parent");
    let method = client.post("/api/local").send();
    assert_eq!(method.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(method.header_str("allow").unwrap().contains("GET"));
    assert_eq!(
        client.options("/api/local").send().status(),
        StatusCode::NO_CONTENT
    );
    let head = client.head("/api/local").send();
    assert_eq!(head.status(), StatusCode::OK);
    assert!(head.text().is_empty());
    for path in ["/api?x=a%2Fb", "/api/?x=a%2Fb"] {
        let response = client.get(path).send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text(), "api");
        assert_eq!(response.header_str("location"), None);
    }
    // A raw parent miss enters the mount before considering the parent's
    // alternate slash route. An exact parent path still wins.
    let child_canonical = client.get("/api/canonical").send();
    assert_eq!(child_canonical.status(), StatusCode::OK);
    assert_eq!(child_canonical.text(), "child canonical");
    assert_eq!(child_canonical.header_str("location"), None);
    assert_eq!(client.get("/api/canonical/").send().text(), "parent");
    let redirect = client.get("/api/slash?x=a%2Fb").send();
    assert_eq!(redirect.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        redirect.header_str("location"),
        Some("/proxy/api/slash/?x=a%2Fb")
    );
}

#[test]
fn encoded_mount_prefixes_are_decoded_once_and_generated_urls_remain_safe() {
    let client = TestClient::new(
        App::builder()
            .config(AppConfig::new().root_path("/proxy"))
            .mount(
                "/café space%2F",
                App::builder().route_entry(child_root_route()).build(),
            )
            .build(),
    );
    let prefix = "/caf%C3%A9%20space%252F";
    let response = client.get(&format!("{prefix}/")).send();
    assert_eq!(
        response.json::<Value>().unwrap(),
        json!({
            "root": format!("/proxy{prefix}"), "url": format!("/proxy{prefix}/")
        })
    );
    let bare = client.get(&format!("{prefix}?raw=%252F")).send();
    assert_eq!(bare.status(), StatusCode::OK);
    assert_eq!(bare.header_str("location"), None);
    assert_eq!(
        bare.json::<Value>().unwrap(),
        json!({
            "root": format!("/proxy{prefix}"), "url": format!("/proxy{prefix}/")
        })
    );
}

#[post("/body")]
async fn body(Json(value): Json<Value>) -> Json<Value> {
    Json(value)
}

#[test]
fn child_and_parent_body_limits_cannot_be_relaxed_across_mounts() {
    for (outer, inner) in [(8, 1024), (1024, 8)] {
        let client = TestClient::new(
            App::builder()
                .config(AppConfig::new().max_body_size(outer))
                .mount(
                    "/api",
                    App::builder()
                        .config(AppConfig::new().max_body_size(inner))
                        .route_entry(body_route())
                        .build(),
                )
                .build(),
        );
        assert_eq!(
            client
                .post("/api/body")
                .json(&json!({"oversized": true}))
                .send()
                .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let response = client.post("/api/body").json(&json!(1)).send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().unwrap(), 1);
    }
}

struct Managed {
    label: &'static str,
    events: Events,
}

impl Middleware for Managed {
    fn before<'a>(
        &'a self,
        context: &'a RequestContext,
        _request: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        for (function, label) in [(true, self.label), (false, self.label)] {
            let events = Arc::clone(&self.events);
            let callback: fastapi_rust::CleanupFn = Box::new(move || {
                Box::pin(async move {
                    record(
                        &events,
                        format!(
                            "{label} {} cleanup",
                            if function { "function" } else { "request" }
                        ),
                    );
                })
            });
            if function {
                context.function_cleanup_stack().push(callback);
            } else {
                context.cleanup_stack().push(callback);
            }
        }
        Box::pin(std::future::ready(ControlFlow::Continue))
    }

    fn after<'a>(
        &'a self,
        _context: &'a RequestContext,
        _request: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        assert!(
            !self
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.ends_with("function cleanup")),
            "all application after hooks retain child function resources"
        );
        record(&self.events, format!("{} after", self.label));
        Box::pin(std::future::ready(response))
    }
}

#[get("/stream")]
async fn stream(State(events): State<Events>, request: &mut Request) -> Response {
    request.background_tasks().add(move || {
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.ends_with("request cleanup"))
        );
        record(&events, "background");
    });
    Response::ok().body(ResponseBody::stream(
        fastapi_rust::http::streaming::ChunkedBytes::new(b"mounted stream".to_vec(), 3),
    ))
}

#[test]
fn function_resources_outlive_each_middleware_and_request_resources_outlive_streams() {
    let events = Events::default();
    let app = App::builder()
        .middleware(Managed {
            label: "parent",
            events: Arc::clone(&events),
        })
        .mount(
            "/api",
            App::builder()
                .state(Arc::clone(&events))
                .middleware(Managed {
                    label: "child",
                    events: Arc::clone(&events),
                })
                .route_entry(stream_route())
                .build(),
        )
        .build();
    let context = RequestContext::new(Cx::for_testing(), 1);
    let mut request = Request::new(Method::Get, "/api/stream");
    let response = ready(app.handle(&context, &mut request));
    assert_eq!(request.path(), "/api/stream");
    assert_eq!(
        *events.lock().unwrap(),
        [
            "child after",
            "parent after",
            "child function cleanup",
            "parent function cleanup"
        ]
    );
    let (_, _, body) = response.into_parts();
    let ResponseBody::Stream(mut stream) = body else {
        panic!("expected unconsumed stream")
    };
    let mut bytes = Vec::new();
    while let Some(chunk) = ready(std::future::poll_fn(|task| stream.as_mut().poll_next(task))) {
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.ends_with("request cleanup"))
        );
        bytes.extend(chunk.unwrap());
    }
    assert_eq!(bytes, b"mounted stream");
    drop(stream);
    ready(
        App::take_background_tasks(&mut request)
            .unwrap()
            .execute_all(),
    );
    ready(context.run_request_cleanups());
    assert_eq!(
        *events.lock().unwrap(),
        [
            "child after",
            "parent after",
            "child function cleanup",
            "parent function cleanup",
            "background",
            "child request cleanup",
            "parent request cleanup",
        ]
    );
}

#[test]
fn cancelling_child_dispatch_restores_parent_services_and_retains_teardown() {
    let events = Events::default();
    let app = App::builder()
        .config(AppConfig::new().root_path("/proxy"))
        .state("parent".to_owned())
        .middleware(Managed {
            label: "parent",
            events: Arc::clone(&events),
        })
        .mount(
            "/api",
            App::builder()
                .state("child".to_owned())
                .middleware(Managed {
                    label: "child",
                    events: Arc::clone(&events),
                })
                .get("/pending", |_, request| {
                    assert_eq!(request.path(), "/pending");
                    assert_eq!(request.root_path(), "/proxy/api");
                    assert_eq!(
                        request
                            .get_extension::<AppState>()
                            .unwrap()
                            .get::<String>()
                            .unwrap(),
                        "child"
                    );
                    std::future::pending::<Response>()
                })
                .build(),
        )
        .build();
    let context = RequestContext::new(Cx::for_testing(), 1);
    let mut request = Request::from_target(Method::Get, "/api/pending?x=%2F").unwrap();
    let mut pending = Box::pin(app.handle(&context, &mut request));
    assert!(
        pending
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(pending);
    assert_eq!(request.path(), "/api/pending");
    assert_eq!(request.root_path(), "/proxy");
    assert_eq!(request.raw_target(), Some("/api/pending?x=%2F"));
    assert_eq!(request.query(), Some("x=%2F"));
    assert_eq!(
        request
            .get_extension::<AppState>()
            .unwrap()
            .get::<String>()
            .unwrap(),
        "parent"
    );
    ready(context.run_request_cleanups());
    assert_eq!(
        *events.lock().unwrap(),
        [
            "child function cleanup",
            "parent function cleanup",
            "child request cleanup",
            "parent request cleanup"
        ]
    );
}

#[test]
fn abandoned_child_cleanup_releases_context_cycles() {
    let resource = Arc::new(());
    let weak = Arc::downgrade(&resource);
    let app = App::builder()
        .mount(
            "/api",
            App::builder()
                .get("/cycle", move |context, _| {
                    let retained = context.clone();
                    let resource = Arc::clone(&resource);
                    context.cleanup_stack().push(Box::new(move || {
                        Box::pin(async move {
                            let _retained = retained;
                            let _resource = resource;
                            std::future::pending::<()>().await;
                        })
                    }));
                    std::future::pending::<Response>()
                })
                .build(),
        )
        .build();
    let context = RequestContext::new(Cx::for_testing(), 1);
    let mut request = Request::new(Method::Get, "/api/cycle");
    let mut dispatch = Box::pin(app.handle(&context, &mut request));
    assert!(
        dispatch
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(dispatch);
    drop(app);
    let mut cleanup = Box::pin(context.run_request_cleanups());
    assert!(
        cleanup
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(cleanup);
    assert!(weak.upgrade().is_some());
    context.discard_cleanups();
    assert!(weak.upgrade().is_none());
}

#[test]
fn invalid_or_duplicate_normalized_mounts_are_rejected() {
    for prefix in [
        "relative",
        "//host",
        "/a/../b",
        "/a/./b",
        "/a?x=1",
        "/a#fragment",
        "/{parameter}",
        "/a\n",
    ] {
        assert!(
            std::panic::catch_unwind(|| App::builder().mount(prefix, App::builder().build()))
                .is_err(),
            "accepted {prefix:?}"
        );
    }
    assert!(
        std::panic::catch_unwind(|| App::builder()
            .mount("/api", App::builder().build())
            .mount("/api/", App::builder().build()))
        .is_err()
    );
}

#[test]
fn mounting_does_not_implicitly_take_ownership_of_child_lifecycle_hooks() {
    let events = Events::default();
    let startup = Arc::clone(&events);
    let shutdown = Arc::clone(&events);
    let child = Arc::new(
        App::builder()
            .on_startup(move || {
                record(&startup, "child startup");
                Ok(())
            })
            .on_shutdown(move || record(&shutdown, "child shutdown"))
            .build(),
    );
    let parent = App::builder().mount("/api", Arc::clone(&child)).build();
    let _ = ready(parent.run_startup_hooks());
    ready(parent.run_shutdown_hooks());
    assert!(events.lock().unwrap().is_empty());
    let _ = ready(child.run_startup_hooks());
    ready(child.run_shutdown_hooks());
    assert_eq!(*events.lock().unwrap(), ["child startup", "child shutdown"]);
}
